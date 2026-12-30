//! Stream one compressed RAR 5 file only when the ordinary reverse
//! batch would not fit. A prepared block is never published as a point
//! until both its output and the restart data have been checked.
use super::*;
use anyhow::ensure;
use sha2::{Digest, Sha256};

pub(super) fn overhead(window: u64) -> u64 {
    3 * (window + 65536)
}

fn digest(at: &Resume, bytes: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(at.unit.to_le_bytes());
    hash.update(at.bit.to_le_bytes());
    hash.update(at.written.to_le_bytes());
    hash.update(at.crc.to_le_bytes());
    hash.update(bytes);
    hash.finalize().into()
}

fn read_copy(path: &Path, at: &Resume, window: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    platform::open_read_no_follow(path)?
        .take(window + 4097)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() > 32
            && bytes.len() as u64 <= window + 4096
            && Some(digest(at, &bytes)) == at.member,
        "invalid RAR decoder snapshot"
    );
    Ok(bytes)
}

fn put(path: &Path, bytes: &[u8], at: &Resume, window: u64) -> Result<()> {
    write_state(path, &mut |out| Ok(out.write_all(bytes)?))?;
    ensure!(
        read_copy(path, at, window)? == bytes,
        "RAR snapshot readback failed"
    );
    Ok(())
}

struct Cut {
    cursor: [u64; 3],
    data: [u8; 32],
    snapshot: [u8; 32],
}

impl Run<'_> {
    // Slot 1 retains the last committed point while slot 0 is replaced.
    // After the journal moves, slot 0 is authoritative. Restore redundancy
    // before releasing the packed bytes, and before starting a resumed run.
    pub(super) fn mirror_member(&self, at: &Resume, stream: &Stream) -> Result<Vec<u8>> {
        let Codec::Rar { window, .. } = stream.codec else {
            bail!("wrong RAR checkpoint format")
        };
        let [a, b] = &self.paths.state;
        let left = read_copy(a, at, window);
        let right = read_copy(b, at, window);
        match (left, right) {
            (Ok(bytes), Ok(_)) => Ok(bytes),
            (Ok(bytes), Err(_)) => {
                put(b, &bytes, at, window)?;
                Ok(bytes)
            }
            (Err(_), Ok(bytes)) => {
                put(a, &bytes, at, window)?;
                Ok(bytes)
            }
            _ => bail!("neither copy of the RAR decoder matches the journal"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn stream_rar(
        &mut self,
        item: &Item,
        stream: &Stream,
        at: &Resume,
        file: &mut File,
        part: &Path,
        out: &Path,
        stretch: &mut Stretch,
    ) -> Result<()> {
        let Codec::Rar { key, window } = stream.codec else {
            unreachable!()
        };
        let start = (at.bit / 8)
            .checked_sub(stream.data_start)
            .context("invalid RAR packed offset")?;
        ensure!(
            at.bit.is_multiple_of(8)
                && start < stream.packed
                && at.written < item.size
                && (at.written == 0) == (start == 0)
                && (start == 0) == at.member.is_none(),
            "invalid RAR checkpoint"
        );
        let stop = self.stop;
        let check = || -> Result<()> {
            if stop.load(Ordering::Relaxed) {
                return Err(io::Error::from(io::ErrorKind::Interrupted).into());
            }
            Ok(())
        };
        let mut full = Sha256::new();
        let mut state = Vec::new();
        let mut cursor = [start, at.written, u64::from(at.crc)];
        let expected: [u8; 32] = if at.member.is_some() {
            let mut saved = self.mirror_member(at, stream)?;
            state = saved.split_off(32);
            file.rewind()?;
            let mut buf = vec![0; BUF_SIZE];
            let mut left = at.written;
            while left > 0 {
                check()?;
                let n = left.min(buf.len() as u64) as usize;
                file.read_exact(&mut buf[..n])?;
                full.update(&buf[..n]);
                left -= n as u64;
            }
            saved
                .try_into()
                .map_err(|_| anyhow!("invalid RAR digest"))?
        } else {
            let mut reference = Sha256::new();
            self.job
                .format
                .rar_member(key)
                .context("missing RAR decoder")?
                .decode(&mut cursor, &mut state, None, |bytes| {
                    check()?;
                    reference.update(bytes);
                    Ok(())
                })?;
            reference.finalize().into()
        };
        // Rehearse every restart with a new decoder. Record the real cuts,
        // since filters may postpone one beyond the nominal step.
        let mut pos = cursor;
        let mut trial = state.clone();
        let mut cuts = Vec::new();
        let step = stream_step().max(window);
        let mut peak = 0;
        while pos[1] < item.size {
            check()?;
            ensure!(cuts.len() < 100_000, "too many RAR restart points");
            let mut hash = Sha256::new();
            let prior = pos[0];
            let limit = (pos[1] + step).min(item.size);
            self.job
                .format
                .rar_member(key)
                .context("missing RAR decoder")?
                .decode(&mut pos, &mut trial, Some(limit), |bytes| {
                    check()?;
                    full.update(bytes);
                    hash.update(bytes);
                    Ok(())
                })?;
            peak = peak.max((pos[1] - at.written).saturating_sub(prior - start));
            cuts.push(Cut {
                cursor: pos,
                data: hash.finalize().into(),
                snapshot: Sha256::digest(&trial).into(),
            });
        }
        ensure!(
            <[u8; 32]>::from(full.finalize()) == expected && Some(pos[2] as u32) == stream.crc,
            "restarted RAR decoder differs from the verified member"
        );
        self.job.check_gaps()?;
        let mut punching = self.job.punch_support();
        let extra = overhead(window) + punching.map_or(0, |p| 2 * p.margin);
        self.ensure_room(
            out,
            "the verified RAR block plan",
            peak.saturating_add(extra),
            None,
            0,
        )?;
        let mut crc = crc32fast::Hasher::new_with_initial(at.crc);
        // Reissue the full prefix on the first punch after a restart (a crash
        // can follow the journal but precede the punch). Later punches need
        // only overlap the last partial allocation unit.
        let mut range = stream.clone();
        for cut in cuts {
            check()?;
            let remaining = item.size - cursor[1];
            let bytes = cut.cursor[1] - cursor[1];
            let need = if punching.is_some() { bytes } else { remaining };
            self.ensure_room(
                out,
                "the next RAR block",
                need.saturating_add(extra),
                None,
                0,
            )?;
            let mut hash = Sha256::new();
            let limit = (cursor[1] + step).min(item.size);
            self.job
                .format
                .rar_member(key)
                .context("missing RAR decoder")?
                .decode(&mut cursor, &mut state, Some(limit), |data| {
                    check()?;
                    file.write_all(data)?;
                    hash.update(data);
                    crc.update(data);
                    stretch.crc.update(data);
                    stretch.len += data.len() as u64;
                    (self.progress.on_bytes)(data.len() as u64);
                    Ok(())
                })?;
            ensure!(
                cursor == cut.cursor
                    && cursor[2] == u64::from(crc.clone().finalize())
                    && <[u8; 32]>::from(hash.finalize()) == cut.data
                    && <[u8; 32]>::from(Sha256::digest(&state)) == cut.snapshot,
                "RAR block changed since rehearsal"
            );
            if cursor[1] == item.size {
                break;
            }
            let mut point = Resume {
                unit: at.unit,
                written: cursor[1],
                bit: (stream.data_start + cursor[0])
                    .checked_mul(8)
                    .context("RAR offset overflow")?,
                crc: cursor[2] as u32,
                member: None,
                stream: None,
            };
            let mut saved = expected.to_vec();
            saved.extend_from_slice(&state);
            point.member = Some(digest(&point, &saved));
            put(&self.paths.state[0], &saved, &point, window)?;
            let since = stretch.written(item, At::Part, false);
            punching = self.save_point(
                file,
                part,
                out,
                point.clone(),
                &range,
                punching,
                Some(since),
            )?;
            if let Some(p) = punching {
                range.data_start = stream
                    .data_start
                    .max((point.bit / 8).saturating_sub(p.margin));
            }
            *stretch = Stretch::after(&point);
            self.job.activity.set(Activity::DecodingAndWriting);
        }
        Ok(())
    }
}

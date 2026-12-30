//! One independent RAR 5 member. Every segment starts on a fresh
//! handle. Only the final segment can validate the member CRC.
use super::*;

pub struct Member<'a> {
    rar: &'a Rar,
    key: usize,
}

impl<'a> Member<'a> {
    pub(super) fn new(rar: &'a Rar, key: usize) -> Self {
        Self { rar, key }
    }

    /// With no target run ordinary UnRAR for the reference digest. Otherwise
    /// decode to a safe block boundary at or after the target. The cursor
    /// holds relative packed and output byte counts and the rolling CRC.
    pub(crate) fn decode(
        &self,
        cursor: &mut [u64; 3],
        state: &mut Vec<u8>,
        target: Option<u64>,
        mut consume: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let f = &self.rar.files[self.key];
        let mut s = Session::open(
            &self.rar.storage,
            0,
            native::RAR_OM_EXTRACT,
            None,
            self.key,
            None,
        )?;
        s.seek_header(f.start)?;
        s.seek(self.key, &self.rar.files)?;
        if s.header.hash_type != native::RAR_HASH_CRC32 || (cursor[1] == 0) != state.is_empty() {
            bail!("missing RAR checksum or inconsistent decoder checkpoint");
        }
        if !state.is_empty() {
            s.load_state(state.len() as u64, f.dict, &mut state.as_slice())?;
            let mut check = Vec::new();
            s.save_state(&mut check)?;
            if check != *state {
                bail!("RAR decoder state did not round trip");
            }
        }
        let before = *cursor;
        let mut end = before[1];
        let (tx, rx) = sync_channel(4);
        *s.shared.data.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        let status = thread::scope(|scope| -> Result<_> {
            let worker = scope.spawn(|| {
                let status = match target {
                    None => s.process(native::RAR_TEST),
                    // SAFETY: only this worker uses the open handle and the
                    // three cursor words. The call retains neither pointer.
                    Some(n) => unsafe {
                        native::RARDecodePiece(s.handle, n as i64, cursor.as_mut_ptr())
                    },
                };
                *s.shared.data.lock().unwrap_or_else(|e| e.into_inner()) = None;
                status
            });
            // Dropping the receiver also unblocks the sender on cancellation.
            for msg in rx {
                if let Msg::Data(bytes) = msg {
                    end = end
                        .checked_add(bytes.len() as u64)
                        .filter(|n| *n <= f.size)
                        .context("RAR decoder exceeded the declared size")?;
                    consume(&bytes)?;
                }
            }
            worker
                .join()
                .map_err(|_| anyhow!("RAR decoder thread failed"))
        })?;
        if status != native::ERAR_SUCCESS {
            return Err(failure(status, false)).context("checking the RAR member");
        }
        state.clear();
        if let Some(limit) = target {
            if end < limit
                || end != cursor[1]
                || cursor[0] <= before[0]
                || cursor[0] > f.pieces[0].1
                || (end == f.size) != (cursor[0] == f.pieces[0].1)
            {
                bail!("invalid RAR block boundary");
            }
            if end < f.size {
                s.save_state(state)?;
            }
        } else if end != f.size {
            bail!("incomplete RAR member");
        }
        Ok(())
    }
}

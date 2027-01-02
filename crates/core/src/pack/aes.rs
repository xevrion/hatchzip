//! WinZip AES-256 encryption of a packed file's data, the AE-2 form, which
//! 7-Zip, WinZip, WinRAR, the zip crate and so HatchZip's own extraction
//! read: <https://www.winzip.com/en/support/aes-encryption/>.
//!
//! An encrypted entry's data is a salt, a two-byte password check value,
//! the compressed bytes encrypted with AES-256 in counter mode, and the
//! first 10 bytes of an HMAC-SHA1 of the encrypted bytes. The key, the HMAC
//! key and the check value come from the password and the salt through
//! PBKDF2-HMAC-SHA1 with 1000 rounds, as the format fixes them.
//!
//! Every entry gets a fresh random salt, so a key of its own. The counter
//! starts at 1 for every entry, so two entries under one key would share a
//! key stream, and XORing them would cancel it.
//!
//! AE-2 leaves the CRC field at zero: the HMAC covers the data, and the
//! CRC of a small file would tell something about what it holds.
//!
//! The password is never written anywhere but into these entries, and only
//! as the salted check value and the HMAC, both of which the format puts in
//! every encrypted entry anyway.

use std::io::{self, Read, Write};

use aes::Aes256;
use aes::cipher::{BlockCipherEncrypt, KeyInit};
use anyhow::{Result, bail};
use hmac::{Hmac, Mac};
use sha1::Sha1;
use zeroize::{Zeroize, Zeroizing};

/// The method an encrypted entry's headers name; the real one is in the
/// AES extra field.
pub const METHOD: u16 = 99;
/// The AES extra field's tag.
pub const TAG: u16 = 0x9901;
/// The AES extra field, its tag and length included.
pub const EXTRA: u64 = 4 + 7;
/// The version of the ZIP spec that describes AES entries.
pub const VERSION_NEEDED: u16 = 51;

const SALT: usize = 16;
const CHECK: usize = 2;
const CODE: usize = 10;
const ROUNDS: u32 = 1000;
const KEY: usize = 32;
/// The salt and the check value, in front of the encrypted bytes.
pub const HEAD: u64 = (SALT + CHECK) as u64;
/// What encryption adds to an entry's data.
pub const OVERHEAD: u64 = (SALT + CHECK + CODE) as u64;

/// A password a pack encrypts with. Wiped from memory when dropped.
///
/// The format leaves the bytes of a password outside ASCII to the tools,
/// so they are the ones 7-Zip reads it as on this system: on Windows the
/// ANSI code page (7-Zip 26 turns every ZIP password into it, its UTF-8
/// branch compiled out), when every character has a form there, and UTF-8
/// everywhere else, as 7-Zip on macOS and Linux reads it. A pack resumed or
/// restored tries every form extraction tries (`zip_password_bytes`) and
/// keeps the one the archive was encrypted with.
#[derive(Clone)]
pub struct Password {
    text: Zeroizing<String>,
    bytes: Zeroizing<Vec<u8>>,
}

impl Password {
    pub fn new(text: &str) -> Result<Self> {
        if text.is_empty() {
            bail!("the password is empty");
        }
        let bytes = forced_form(text)
            .or_else(|| crate::platform::ansi_bytes(text))
            .unwrap_or_else(|| text.as_bytes().to_vec());
        Ok(Self {
            text: Zeroizing::new(text.to_owned()),
            bytes: Zeroizing::new(bytes),
        })
    }

    /// Every form the password may have been encrypted with, the one this
    /// system writes first.
    pub(super) fn forms(&self) -> Vec<Zeroizing<Vec<u8>>> {
        let mut out = vec![self.bytes.clone()];
        for form in crate::archive::zip_password_bytes(&self.text) {
            if !out.iter().any(|o| **o == form) {
                out.push(Zeroizing::new(form));
            }
        }
        out
    }

    /// The same password in another form, as an archive was found to be
    /// encrypted with.
    pub(super) fn in_form(&self, bytes: &[u8]) -> Self {
        Self {
            text: self.text.clone(),
            bytes: Zeroizing::new(bytes.to_vec()),
        }
    }

    /// The password as it was given.
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    /// The bytes the entries are encrypted with, for a reader that takes
    /// bytes rather than text.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Lets the tests encrypt with a form another system would write:
/// `HATCHZIP_PACK_PASSWORD_FORM=<encoding label>`, such as `windows-1250`.
/// Debug builds only.
fn forced_form(text: &str) -> Option<Vec<u8>> {
    let label = super::knob("HATCHZIP_PACK_PASSWORD_FORM")?;
    let page = encoding_rs::Encoding::for_label(label.as_bytes())?;
    let (bytes, _, unmappable) = page.encode(text);
    (!unmappable).then(|| bytes.into_owned())
}

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password(..)")
    }
}

/// The keys of one entry, from the password and that entry's salt.
struct Keys {
    ctr: Ctr,
    mac: Hmac<Sha1>,
    check: [u8; CHECK],
}

fn derive(password: &Password, salt: &[u8]) -> Keys {
    let mut out = Zeroizing::new([0u8; 2 * KEY + CHECK]);
    pbkdf2::pbkdf2_hmac::<Sha1>(password.as_bytes(), salt, ROUNDS, &mut out[..]);
    Keys {
        ctr: Ctr {
            cipher: Aes256::new_from_slice(&out[..KEY]).expect("a 32-byte key"),
            counter: 1,
            stream: [0; 16],
            used: 16,
        },
        mac: <Hmac<Sha1> as KeyInit>::new_from_slice(&out[KEY..2 * KEY])
            .expect("HMAC takes a key of any length"),
        check: [out[2 * KEY], out[2 * KEY + 1]],
    }
}

/// AES in counter mode as WinZip does it: no nonce, a counter from 1,
/// little endian.
struct Ctr {
    cipher: Aes256,
    counter: u128,
    stream: [u8; 16],
    /// How much of `stream` is used up.
    used: usize,
}

impl Ctr {
    fn apply(&mut self, mut data: &mut [u8]) {
        // Whole blocks a batch at a time, which lets the cipher pipeline
        // them; the ends of a call go through `stream`.
        const BATCH: usize = 32;
        while !data.is_empty() {
            if self.used == 16 && data.len() >= 16 {
                let n = (data.len() / 16).min(BATCH);
                let mut blocks = [aes::Block::default(); BATCH];
                for b in &mut blocks[..n] {
                    b.copy_from_slice(&self.counter.to_le_bytes());
                    self.counter += 1;
                }
                self.cipher.encrypt_blocks(&mut blocks[..n]);
                let (whole, rest) = std::mem::take(&mut data).split_at_mut(n * 16);
                for (chunk, b) in whole.chunks_exact_mut(16).zip(&blocks) {
                    for (x, k) in chunk.iter_mut().zip(b.iter()) {
                        *x ^= k;
                    }
                }
                for b in &mut blocks[..n] {
                    b.as_mut_slice().zeroize();
                }
                data = rest;
                continue;
            }
            if self.used == 16 {
                let mut b = aes::Block::from(self.counter.to_le_bytes());
                self.cipher.encrypt_block(&mut b);
                self.stream.copy_from_slice(&b);
                b.as_mut_slice().zeroize();
                self.counter += 1;
                self.used = 0;
            }
            let n = data.len().min(16 - self.used);
            for (x, k) in data[..n].iter_mut().zip(&self.stream[self.used..]) {
                *x ^= k;
            }
            self.used += n;
            data = &mut data[n..];
        }
    }
}

impl Drop for Ctr {
    fn drop(&mut self) {
        self.stream.zeroize();
    }
}

/// Encrypts what is written through it into `inner`, after the salt and
/// the check value. [`Encrypt::finish`] writes the authentication code.
pub(super) struct Encrypt<W: Write> {
    inner: W,
    keys: Keys,
    buf: Zeroizing<Vec<u8>>,
}

impl<W: Write> Encrypt<W> {
    pub fn new(mut inner: W, password: &Password) -> io::Result<Self> {
        let mut salt = [0u8; SALT];
        getrandom::fill(&mut salt)
            .map_err(|e| io::Error::other(format!("reading random bytes from the system: {e}")))?;
        let keys = derive(password, &salt);
        inner.write_all(&salt)?;
        inner.write_all(&keys.check)?;
        Ok(Self {
            inner,
            keys,
            buf: Zeroizing::new(Vec::new()),
        })
    }

    pub fn finish(mut self) -> io::Result<W> {
        let code = self.keys.mac.clone().finalize().into_bytes();
        self.inner.write_all(&code[..CODE])?;
        Ok(self.inner)
    }
}

impl Encrypt<Vec<u8>> {
    /// What was encrypted since the last call, for a writer that hands the
    /// data over in pieces.
    pub fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.inner)
    }
}

impl<W: Write> Write for Encrypt<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.clear();
        self.buf.extend_from_slice(data);
        self.keys.ctr.apply(&mut self.buf);
        self.keys.mac.update(&self.buf);
        // Whole, or the key stream and the HMAC would run ahead of what
        // was written.
        self.inner.write_all(&self.buf)?;
        self.buf.zeroize();
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// The salt and check value did not come from this password.
#[derive(Debug)]
pub struct CheckFailed;

/// Decrypts an entry's encrypted bytes as they are read from `inner`, which
/// holds those bytes and nothing else, and keeps the HMAC of them for
/// [`Decrypt::authentic`].
pub(super) struct Decrypt<R: Read> {
    inner: R,
    keys: Keys,
}

impl<R: Read> Decrypt<R> {
    /// `head` is the salt and check value in front of the encrypted bytes.
    /// Refused when the check value is not this password's; it is two
    /// bytes, so one wrong password in 65,536 passes, and only the
    /// authentication code tells those apart.
    pub fn new(inner: R, password: &Password, head: &[u8]) -> Result<Self, CheckFailed> {
        let (salt, check) = head.split_at(SALT);
        let keys = derive(password, salt);
        if keys.check != check {
            return Err(CheckFailed);
        }
        Ok(Self { inner, keys })
    }

    pub fn inner(&self) -> &R {
        &self.inner
    }

    /// Whether `code`, the 10 bytes after the encrypted ones, is the HMAC of
    /// everything read so far. Compared in constant time.
    pub fn authentic(&self, code: &[u8]) -> bool {
        code.len() == CODE && self.keys.mac.clone().verify_truncated_left(code).is_ok()
    }
}

impl<R: Read> Read for Decrypt<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.keys.mac.update(&buf[..n]);
        self.keys.ctr.apply(&mut buf[..n]);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is encrypted decrypts with the same password and authenticates
    /// with no other. Lengths around the block size and the batch cover
    /// every path through the counter. The writer's tests read whole
    /// entries back through the zip crate.
    #[test]
    fn only_the_same_password_decrypts() {
        let password = Password::new("caf\u{e9} pass").unwrap();
        for len in [0usize, 1, 15, 16, 17, 31, 512, 513, 70_001] {
            let data: Vec<u8> = (0..len).map(|i| (i * 7 + i / 3) as u8).collect();
            let mut enc = Encrypt::new(Vec::new(), &password).unwrap();
            // Odd write sizes, so the stream carries across calls.
            for chunk in data.chunks(13) {
                enc.write_all(chunk).unwrap();
            }
            let sealed = enc.finish().unwrap();
            assert_eq!(sealed.len() as u64, len as u64 + OVERHEAD);

            let (head, rest) = sealed.split_at(HEAD as usize);
            let (body, code) = rest.split_at(rest.len() - CODE);
            let mut dec = Decrypt::new(body, &password, head).unwrap();
            let mut back = Vec::new();
            dec.read_to_end(&mut back).unwrap();
            assert_eq!(back, data, "{len}");
            assert!(dec.authentic(code), "{len}");
            let mut bad = code.to_vec();
            bad[0] ^= 1;
            assert!(!dec.authentic(&bad), "{len}");

            let other = Password::new("other").unwrap();
            // The check value can pass by chance; the code never does.
            if let Ok(mut d) = Decrypt::new(body, &other, head) {
                io::copy(&mut d, &mut io::sink()).unwrap();
                assert!(!d.authentic(code), "{len}");
            }
        }
    }

    #[test]
    fn an_empty_password_is_refused() {
        assert!(Password::new("").is_err());
    }
}

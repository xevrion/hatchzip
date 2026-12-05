//! One flat JSON object per line, written and read by hand so the probe
//! needs nothing beyond libc. Values are strings, numbers and booleans; there
//! is no nesting, and the reader refuses anything else.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::time::Duration;

use crate::sys;

/// A result line being built. Every line starts with the same four keys, so
/// a file of mixed runs can be filtered with `grep`.
pub struct Line {
    buf: String,
}

impl Line {
    pub fn new(label: &str, suite: &str, check: &str) -> Self {
        let line = Line {
            buf: String::from("{\"v\":1"),
        };
        line.str("label", label)
            .str("suite", suite)
            .str("check", check)
    }

    fn key(&mut self, key: &str) {
        self.buf.push(',');
        quote(&mut self.buf, key);
        self.buf.push(':');
    }

    pub fn str(mut self, key: &str, value: &str) -> Self {
        self.key(key);
        quote(&mut self.buf, value);
        self
    }

    pub fn num(mut self, key: &str, value: u64) -> Self {
        self.key(key);
        let _ = write!(self.buf, "{value}");
        self
    }

    pub fn int(mut self, key: &str, value: i64) -> Self {
        self.key(key);
        let _ = write!(self.buf, "{value}");
        self
    }

    /// Device and inode numbers and filesystem ids go out as strings: they
    /// are compared, never added up, and a 64-bit one does not survive a
    /// JSON reader that keeps numbers as doubles.
    pub fn id(self, key: &str, value: u64) -> Self {
        self.str(key, &value.to_string())
    }

    pub fn float(mut self, key: &str, value: f64) -> Self {
        self.key(key);
        let value = if value.is_finite() { value } else { 0.0 };
        let _ = write!(self.buf, "{value:.3}");
        self
    }

    pub fn flag(mut self, key: &str, value: bool) -> Self {
        self.key(key);
        self.buf.push_str(if value { "true" } else { "false" });
        self
    }

    pub fn ms(self, key: &str, took: Duration) -> Self {
        self.float(key, took.as_secs_f64() * 1000.0)
    }

    /// The call worked.
    pub fn ok(self) -> Self {
        self.flag("ok", true).int("errno", 0)
    }

    /// The call failed; the errno number differs per system, so its name
    /// goes out too.
    pub fn fail(self, err: &io::Error) -> Self {
        let code = err.raw_os_error().unwrap_or(-1);
        self.flag("ok", false)
            .int("errno", i64::from(code))
            .str("errno_name", sys::errno_name(code))
            .str("err", &err.to_string())
    }

    pub fn outcome<T>(self, result: &io::Result<T>) -> Self {
        match result {
            Ok(_) => self.ok(),
            Err(err) => self.fail(err),
        }
    }

    /// Every call worked, but what came back is not what an extractor needs.
    pub fn wrong(self, why: &str) -> Self {
        self.flag("ok", false).int("errno", 0).str("err", why)
    }

    /// The check did not run here.
    pub fn skipped(self, why: &str) -> Self {
        self.flag("ok", false).flag("skipped", true).str("why", why)
    }

    pub fn finish(mut self) -> String {
        self.buf.push('}');
        self.buf
    }
}

fn quote(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Reads one line back. Numbers and booleans come back as their text, which
/// is all `compare` needs. `None` for anything that is not one flat object,
/// so stray lines in a collected log are skipped, not misread.
pub fn parse(line: &str) -> Option<BTreeMap<String, String>> {
    let mut p = Parser {
        s: line.trim().as_bytes(),
        i: 0,
    };
    p.eat(b'{')?;
    let mut map = BTreeMap::new();
    p.space();
    if p.peek()? == b'}' {
        p.i += 1;
    } else {
        loop {
            p.space();
            let key = p.string()?;
            p.space();
            p.eat(b':')?;
            p.space();
            let value = if p.peek()? == b'"' {
                p.string()?
            } else {
                p.bare()?
            };
            map.insert(key, value);
            p.space();
            match p.next()? {
                b',' => {}
                b'}' => break,
                _ => return None,
            }
        }
    }
    p.space();
    (p.i == p.s.len()).then_some(map)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.i += 1;
        Some(b)
    }

    fn eat(&mut self, want: u8) -> Option<()> {
        (self.next()? == want).then_some(())
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.i += 1;
        }
    }

    fn string(&mut self) -> Option<String> {
        self.eat(b'"')?;
        let mut out = Vec::new();
        loop {
            match self.next()? {
                b'"' => break,
                b'\\' => match self.next()? {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'u' => {
                        let hex = self.s.get(self.i..self.i + 4)?;
                        self.i += 4;
                        let code = u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
                        // A lone surrogate half has no character of its own.
                        let c = char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER);
                        out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                    }
                    other => out.push(other),
                },
                other => out.push(other),
            }
        }
        String::from_utf8(out).ok()
    }

    fn bare(&mut self) -> Option<String> {
        let start = self.i;
        while let Some(b) = self.peek() {
            if matches!(b, b',' | b'}' | b' ' | b'\t') {
                break;
            }
            // An object or a list as a value: not a line this probe wrote.
            if matches!(b, b'{' | b'[' | b'"') {
                return None;
            }
            self.i += 1;
        }
        (self.i > start).then(|| String::from_utf8_lossy(&self.s[start..self.i]).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_reads_back() {
        let line = Line::new("adb-shell", "fd", "punch_hole")
            .ok()
            .num("bytes", 1 << 40)
            .int("delta", -3)
            .id("st_ino", u64::MAX)
            .float("mb_per_s", 12.34567)
            .flag("blocks_dropped", true)
            .str("path", "a \"quoted\"\\ name\nwith a line break\u{1}")
            .finish();
        let map = parse(&line).expect("flat object");
        assert_eq!(map["v"], "1");
        assert_eq!(map["label"], "adb-shell");
        assert_eq!(map["suite"], "fd");
        assert_eq!(map["check"], "punch_hole");
        assert_eq!(map["ok"], "true");
        assert_eq!(map["errno"], "0");
        assert_eq!(map["bytes"], (1u64 << 40).to_string());
        assert_eq!(map["delta"], "-3");
        assert_eq!(map["st_ino"], u64::MAX.to_string());
        assert_eq!(map["mb_per_s"], "12.346");
        assert_eq!(map["blocks_dropped"], "true");
        assert_eq!(map["path"], "a \"quoted\"\\ name\nwith a line break\u{1}");
    }

    #[test]
    fn a_failure_names_its_errno() {
        let err = io::Error::from_raw_os_error(libc::EPERM);
        let map = parse(&Line::new("l", "s", "c").fail(&err).finish()).unwrap();
        assert_eq!(map["ok"], "false");
        assert_eq!(map["errno"], libc::EPERM.to_string());
        assert_eq!(map["errno_name"], "EPERM");
    }

    #[test]
    fn other_text_is_not_a_line() {
        for text in [
            "",
            "--------- beginning of main",
            "{\"a\":{\"nested\":1}}",
            "{\"a\":[1]}",
            "{\"a\":1} trailing",
            "{\"a\":1",
            "{\"a\"}",
        ] {
            assert!(parse(text).is_none(), "{text:?}");
        }
        assert!(parse("{}").unwrap().is_empty());
        assert_eq!(
            parse(" { \"a\" : 1 , \"b\" : \"\\u0041\" } ").unwrap()["b"],
            "A"
        );
    }
}

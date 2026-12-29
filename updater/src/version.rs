//! Versions as Cargo writes them: `1.2.3`, `1.2.3-rc.1`, `1.2.3+build`.

use std::cmp::Ordering;
use std::fmt;

#[derive(Debug, Clone)]
pub struct Version {
    core: [u64; 3],
    pre: Option<String>,
    text: String,
}

impl Version {
    /// Only digits, ASCII letters, dots, `-` and `+`, so a version can go
    /// into a download URL as it is.
    pub fn parse(text: &str) -> Option<Self> {
        if text.is_empty()
            || text.len() > 64
            || !text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
        {
            return None;
        }
        let (without_build, build) = match text.split_once('+') {
            Some((v, b)) => (v, Some(b)),
            None => (text, None),
        };
        // Dot-separated identifiers, none empty, as semver has them.
        let identifiers = |s: &str| s.split('.').all(|i| !i.is_empty() && !i.contains('+'));
        if build.is_some_and(|b| !identifiers(b)) {
            return None;
        }
        let (core, pre) = match without_build.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let mut number = || {
            let part = parts.next()?;
            // `01` is not a version number, and accepting it would let two
            // spellings of one version compare equal.
            if part.len() > 1 && part.starts_with('0') {
                return None;
            }
            part.parse::<u64>().ok()
        };
        let core = [number()?, number()?, number()?];
        let leading_zero =
            |i: &str| i.len() > 1 && i.starts_with('0') && i.bytes().all(|b| b.is_ascii_digit());
        if parts.next().is_some()
            || pre.is_some_and(|p| !identifiers(p) || p.split('.').any(leading_zero))
        {
            return None;
        }
        Some(Self {
            core,
            pre: pre.map(str::to_owned),
            text: text.to_owned(),
        })
    }

    pub fn is_pre_release(&self) -> bool {
        self.pre.is_some()
    }

    pub fn same_text(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                // A release comes after its own release candidates.
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => pre_release(a, b),
            })
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Version {}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Dot by dot, numbers as numbers (`rc.10` after `rc.2`) and before words.
fn pre_release(a: &str, b: &str) -> Ordering {
    let mut a = a.split('.');
    let mut b = b.split('.');
    loop {
        match (a.next(), b.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let order = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Version;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn orders_like_semver() {
        let order = [
            "0.1.9",
            "0.1.10",
            "0.2.0-rc.1",
            "0.2.0-rc.2",
            "0.2.0-rc.10",
            "0.2.0",
            "0.2.1",
            "1.0.0",
        ];
        for pair in order.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{} < {}", pair[0], pair[1]);
        }
        assert_eq!(v("0.2.0+abc").cmp(&v("0.2.0")), std::cmp::Ordering::Equal);
        assert_eq!(v("0.2.0+abc"), v("0.2.0"));
        assert!(Version::parse("0.2.0-01a").is_some());
    }

    #[test]
    fn refuses_what_could_break_a_url_or_compare_wrong() {
        for bad in [
            "",
            "0.2",
            "0.2.0.1",
            "v0.2.0",
            "0.2.0-",
            "0.02.0",
            "0.2.0-rc.01",
            "0.2.0/../x",
            "0.2.0?x",
            "0.2.0 ",
            "1.2.3-rc..1",
            "1.2.3-rc.",
            "1.2.3+a+b",
            "1.2.3+",
        ] {
            assert!(Version::parse(bad).is_none(), "{bad:?}");
        }
    }
}

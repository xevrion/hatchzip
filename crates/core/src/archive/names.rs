//! How a ZIP entry's name is read when the archive does not say. A name is
//! UTF-8 when its entry sets the language encoding flag (general purpose
//! bit 11) or carries an Info-ZIP Unicode Path field whose checksum matches
//! the name, which the zip crate applies itself. Any other name is in
//! whatever code page the system that made the archive used: Windows
//! Explorer, WinRAR and older tools write CP932 on Japanese Windows, GBK on
//! Chinese, and so on. The zip crate reads those as CP437, which turns
//! `日本語.txt` into mojibake.
//!
//! One encoding is chosen per archive, from every such name together, and
//! only when the evidence is strong; otherwise names stay CP437, as they
//! always were. A run records the choice in its journal, so a resume reads
//! the names the same way whatever the detection would say by then.

use std::fmt;
use std::str::FromStr;

use encoding_rs::Encoding;
use serde::{Deserialize, Serialize};

/// What names without the UTF-8 flag are read as.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NameEncoding {
    /// The original IBM PC code page, which the ZIP format names as the
    /// default, and what HatchZip always read such names as before.
    #[serde(rename = "cp437")]
    Cp437,
    /// Shift-JIS as Japanese Windows writes it.
    #[serde(rename = "cp932")]
    Cp932,
    /// Simplified Chinese Windows (CP936), read as GB18030, which contains it.
    #[serde(rename = "gbk")]
    Gbk,
    /// Traditional Chinese Windows (CP950).
    #[serde(rename = "big5")]
    Big5,
    /// Korean Windows (CP949, the Unified Hangul Code extension of EUC-KR).
    #[serde(rename = "euc-kr")]
    EucKr,
    /// Russian DOS and the console code page of Russian Windows, which
    /// Windows Explorer and old tools write names in.
    #[serde(rename = "cp866")]
    Cp866,
    /// Russian Windows' ANSI code page.
    #[serde(rename = "cp1251")]
    Cp1251,
    /// Turkish DOS and the console code page of Turkish Windows, which
    /// Windows Explorer writes names in.
    #[serde(rename = "cp857")]
    Cp857,
    /// UTF-8 without the flag; bytes that are not UTF-8 become U+FFFD.
    #[serde(rename = "utf-8")]
    Utf8,
}

use NameEncoding::*;

impl NameEncoding {
    /// Every encoding, in the order help text lists them.
    pub const ALL: [Self; 9] = [Cp437, Cp932, Gbk, Big5, EucKr, Cp866, Cp1251, Cp857, Utf8];

    /// The name `--name-encoding` takes and the journal records.
    pub fn name(self) -> &'static str {
        match self {
            Cp437 => "cp437",
            Cp932 => "cp932",
            Gbk => "gbk",
            Big5 => "big5",
            EucKr => "euc-kr",
            Cp866 => "cp866",
            Cp1251 => "cp1251",
            Cp857 => "cp857",
            Utf8 => "utf-8",
        }
    }

    /// How output names it.
    pub fn label(self) -> &'static str {
        match self {
            Cp437 => "CP437",
            Cp932 => "CP932 (Shift-JIS)",
            Gbk => "GBK",
            Big5 => "Big5",
            EucKr => "EUC-KR",
            Cp866 => "CP866",
            Cp1251 => "CP1251",
            Cp857 => "CP857",
            Utf8 => "UTF-8",
        }
    }

    /// The decoder, or `None` for CP437 and CP857, which `encoding_rs` does
    /// not have; [`Self::decode`] reads those from a table.
    pub(crate) fn decoder(self) -> Option<&'static Encoding> {
        match self {
            Cp437 | Cp857 => None,
            Cp932 => Some(encoding_rs::SHIFT_JIS),
            Gbk => Some(encoding_rs::GBK),
            Big5 => Some(encoding_rs::BIG5),
            EucKr => Some(encoding_rs::EUC_KR),
            Cp866 => Some(encoding_rs::IBM866),
            Cp1251 => Some(encoding_rs::WINDOWS_1251),
            Utf8 => Some(encoding_rs::UTF_8),
        }
    }

    pub(crate) fn decode(self, raw: &[u8]) -> String {
        if let Some(d) = self.decoder() {
            return d.decode_without_bom_handling(raw).0.into_owned();
        }
        let high = if self == Cp857 {
            &CP857_HIGH
        } else {
            &CP437_HIGH
        };
        raw.iter()
            .map(|&b| match b {
                0..0x80 => char::from(b),
                _ => high[usize::from(b - 0x80)],
            })
            .collect()
    }
}

/// How unflagged ZIP entry names are decoded when opening an archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NameMode {
    /// Auto-detect from unflagged names that are not valid UTF-8.
    Auto,
    /// Resume an auto-detected run using its recorded encoding: still decode
    /// only unflagged names that are not valid UTF-8.
    Detected(NameEncoding),
    /// User explicitly requested `--name-encoding`: decode every unflagged
    /// non-ASCII name (except UTF-8, which stays UTF-8).
    Explicit(NameEncoding),
}

impl NameMode {
    pub(crate) fn from_explicit(names: Option<NameEncoding>) -> Self {
        match names {
            Some(enc) => Self::Explicit(enc),
            None => Self::Auto,
        }
    }
}

const CP437_HIGH: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', //
    'É', 'æ', 'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', //
    'á', 'í', 'ó', 'ú', 'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', //
    '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐', //
    '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧', //
    '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐', '▀', //
    'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩', //
    '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{a0}',
];

/// As Windows maps it. 0xD5, 0xE7 and 0xF2 are no characters there.
const CP857_HIGH: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ı', 'Ä', 'Å', //
    'É', 'æ', 'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'İ', 'Ö', 'Ü', 'ø', '£', 'Ø', 'Ş', 'ş', //
    'á', 'í', 'ó', 'ú', 'ñ', 'Ñ', 'Ğ', 'ğ', '¿', '®', '¬', '½', '¼', '¡', '«', '»', //
    '░', '▒', '▓', '│', '┤', 'Á', 'Â', 'À', '©', '╣', '║', '╗', '╝', '¢', '¥', '┐', //
    '└', '┴', '┬', '├', '─', '┼', 'ã', 'Ã', '╚', '╔', '╩', '╦', '╠', '═', '╬', '¤', //
    'º', 'ª', 'Ê', 'Ë', 'È', '\u{fffd}', 'Í', 'Î', 'Ï', '┘', '┌', '█', '▄', '¦', 'Ì', '▀', //
    'Ó', 'ß', 'Ô', 'Ò', 'õ', 'Õ', 'µ', '\u{fffd}', '×', 'Ú', 'Û', 'Ù', 'ì', 'ÿ', '¯', '´', //
    '\u{ad}', '±', '\u{fffd}', '¾', '¶', '§', '÷', '¸', '°', '¨', '·', '¹', '³', '²', '■',
    '\u{a0}',
];

impl fmt::Display for NameEncoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for NameEncoding {
    type Err = String;

    /// The names above, the code page numbers, and the usual other names
    /// for each, in any case and with or without `-` or `_`.
    fn from_str(s: &str) -> Result<Self, String> {
        let key: String = s
            .chars()
            .filter(|c| !matches!(c, '-' | '_' | ' '))
            .collect::<String>()
            .to_ascii_lowercase();
        Ok(match key.as_str() {
            "cp437" | "ibm437" | "437" => Cp437,
            "cp932" | "932" | "shiftjis" | "sjis" | "windows31j" | "mskanji" => Cp932,
            "gbk" | "cp936" | "936" | "gb2312" | "gb18030" => Gbk,
            "big5" | "cp950" | "950" => Big5,
            "euckr" | "cp949" | "949" | "uhc" => EucKr,
            "cp866" | "ibm866" | "866" => Cp866,
            "cp1251" | "windows1251" | "1251" => Cp1251,
            "cp857" | "ibm857" | "857" => Cp857,
            "utf8" => Utf8,
            _ => {
                let names: Vec<&str> = Self::ALL.iter().map(|e| e.name()).collect();
                return Err(format!(
                    "unknown name encoding '{s}'. Use one of {}",
                    names.join(", ")
                ));
            }
        })
    }
}

/// How likely a character is in a file name written in an encoding: one of
/// the characters that language writes every day, one it writes rarely,
/// or one that points to some other encoding read wrongly.
#[derive(Clone, Copy)]
enum Fit {
    Common,
    Rare,
    Unlikely,
}

/// The encodings detection chooses from. CP1251 is left out: every byte is
/// a character in it, as in CP866, and Cyrillic in either reads as letters
/// in the other, so names made on Russian systems are taken for the code
/// page Windows Explorer writes them in. `--name-encoding` reaches it.
/// CP857 is not scored: [`turkish`] tells it.
const CANDIDATES: [NameEncoding; 5] = [Cp932, Gbk, Big5, EucKr, Cp866];

/// How far ahead of CP437, and of every other candidate, the best one has
/// to score, out of 1.
const LEAD_OVER_CP437: f64 = 0.25;
const LEAD_OVER_OTHERS: f64 = 0.15;
/// The lowest score an encoding is chosen with.
const LEAST: f64 = 0.75;
/// The same for Turkish, which is chosen without comparing it to the others.
const LEAST_TURKISH: f64 = 0.9;
/// The fewest characters outside ASCII it takes: one is never enough to
/// tell anything.
const FEWEST: u32 = 2;

/// Picks the encoding of `names`, the names of one archive that are neither
/// flagged as UTF-8 nor valid UTF-8, falling back to CP437 when unsure.
pub(crate) fn detect(names: &[&[u8]]) -> NameEncoding {
    if turkish(names) {
        return Cp857;
    }
    let cp437 = score(Cp437, names).map_or(0.0, |t| t.score());
    let mut scored: Vec<(NameEncoding, Tally)> = CANDIDATES
        .iter()
        .filter_map(|&e| score(e, names).map(|t| (e, t)))
        .collect();
    scored.sort_by(|a, b| b.1.score().total_cmp(&a.1.score()));
    let Some((_, tally)) = scored.first() else {
        return Cp437;
    };
    let top = tally.score();
    let strong =
        |t: &Tally| t.chars >= FEWEST && t.score() >= LEAST && t.score() >= cp437 + LEAD_OVER_CP437;
    if !strong(tally) {
        return Cp437;
    }
    let close: Vec<NameEncoding> = scored
        .iter()
        .filter(|(_, t)| t.score() > top - LEAD_OVER_OTHERS)
        .map(|(e, _)| *e)
        .collect();
    match close[..] {
        [only] => only,
        // Korean names fall wholly in rows that GBK and Big5 fill with
        // everyday hanzi, so all three read them as plausible text. Which
        // syllables they make tells them apart: a few hundred of the 2,350
        // make up most Korean text, while Chinese read as EUC-KR gives any
        // of them.
        _ if close.contains(&EucKr)
            && close.iter().all(|e| matches!(e, Gbk | Big5 | EucKr))
            && scored.iter().any(|(e, t)| *e == EucKr && strong(t))
            && korean(names) =>
        {
            EucKr
        }
        _ => Cp437,
    }
}

#[derive(Default)]
struct Tally {
    /// Twice the common characters, plus the rare ones.
    points: u32,
    /// Characters outside ASCII.
    chars: u32,
}

impl Tally {
    fn add(&mut self, fit: Fit) {
        self.chars += 1;
        self.points += match fit {
            Fit::Common => 2,
            Fit::Rare => 1,
            Fit::Unlikely => 0,
        };
    }

    fn score(&self) -> f64 {
        if self.chars == 0 {
            return 0.0;
        }
        f64::from(self.points) / f64::from(2 * self.chars)
    }
}

/// How plausible `names` are in `encoding`, or `None` if one of them is not
/// valid in it at all.
fn score(encoding: NameEncoding, names: &[&[u8]]) -> Option<Tally> {
    let mut tally = Tally::default();
    for name in names {
        if let Some(decoder) = encoding.decoder() {
            decoder.decode_without_bom_handling_and_without_replacement(name)?;
        }
        match encoding {
            Cp437 => cp437(name, &mut tally),
            Cp866 => cp866(name, &mut tally),
            Cp932 => shift_jis(name, &mut tally),
            Gbk => double(name, &mut tally, gbk),
            Big5 => double(name, &mut tally, big5),
            EucKr => double(name, &mut tally, euc_kr),
            Cp1251 | Cp857 | Utf8 => return None,
        }
    }
    Some(tally)
}

/// Accented letters in Western names are a few among ASCII ones. Words
/// mostly made of bytes outside ASCII are what a double-byte encoding, or
/// Cyrillic, read as CP437 looks like.
fn cp437(name: &[u8], tally: &mut Tally) {
    for word in name.split(|b| b.is_ascii() && !b.is_ascii_alphanumeric()) {
        let high = word.iter().filter(|b| !b.is_ascii()).count();
        let sparse = high * 2 <= word.len();
        for &b in word.iter().filter(|b| !b.is_ascii()) {
            let letter = matches!(b, 0x80..=0x9A | 0xA0..=0xA5 | 0xE1);
            tally.add(if letter && sparse {
                Fit::Common
            } else {
                Fit::Unlikely
            });
        }
    }
}

/// Russian letters, in words of their own. Shift-JIS puts a byte CP866
/// reads as a capital letter before nearly every character, often next to
/// an ASCII one, so a capital after a small letter, or a letter beside a
/// Latin one or a symbol names seldom have, does not count.
fn cp866(name: &[u8], tally: &mut Tally) {
    let upper = |b: u8| matches!(b, 0x80..=0x9F | 0xF0);
    let lower = |b: u8| matches!(b, 0xA0..=0xAF | 0xE0..=0xEF | 0xF1);
    let latin =
        |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_alphabetic() || b"@[\\]^`{|}~".contains(b));
    for (i, &b) in name.iter().enumerate() {
        if b.is_ascii() {
            continue;
        }
        let prev = i.checked_sub(1).and_then(|j| name.get(j));
        let next = name.get(i + 1);
        let fits = (upper(b) || lower(b))
            && !latin(prev)
            && !latin(next)
            && !(upper(b) && prev.is_some_and(|&p| lower(p)));
        tally.add(if fits { Fit::Common } else { Fit::Unlikely });
    }
}

/// Whether `names`, read as CP857, are Turkish. It is asked before the
/// scores are, because they can't tell: CP857 puts most of its letters where
/// CP437 has them, and Shift-JIS reads `ı` or `ş` and the letter after it as
/// one kanji, so `şarkılar` scores as Japanese.
///
/// The letters that differ settle it. `ş` and `ğ` are `ƒ` and `º` in CP437,
/// which no word holds. Other systems do write words with those bytes, such
/// as `č` and `ž` in CP852, so Turkish usually needs one of those next to
/// `ı`, `ö` or `ü`. Some positions are enough on their own: uppercase `Ş` is
/// not a letter in CP852, uppercase `Ğ` only follows a vowel, lowercase `ı`
/// between lowercase letters is not its uppercase Ź, uppercase `İ` starts a
/// word, and word-final `ğ` after a vowel is Turkish. All letters also have
/// to stand where Turkish has them: within a word, in its case, and `ğ`
/// only after a vowel.
fn turkish(names: &[&[u8]]) -> bool {
    // ü â ç î ı ö û ş ğ, then Ç İ Ö Ü Ş Ğ.
    let lower = |b: u8| {
        b.is_ascii_lowercase()
            || matches!(
                b,
                0x81 | 0x83 | 0x87 | 0x8C | 0x8D | 0x94 | 0x96 | 0x9F | 0xA7
            )
    };
    let upper =
        |b: u8| b.is_ascii_uppercase() || matches!(b, 0x80 | 0x98 | 0x99 | 0x9A | 0x9E | 0xA6);
    let vowel = |b: u8| {
        b"aeiouAEIOU".contains(&b)
            || matches!(
                b,
                0x81 | 0x83 | 0x8C | 0x8D | 0x94 | 0x96 | 0x98 | 0x99 | 0x9A
            )
    };
    let mut tally = Tally::default();
    let (mut consonant, mut own_vowel, mut strong) = (false, false, false);
    for name in names {
        for (i, &b) in name.iter().enumerate().filter(|(_, b)| !b.is_ascii()) {
            let prev = i.checked_sub(1).map_or(0, |j| name[j]);
            let next = name.get(i + 1).copied().unwrap_or(0);
            let in_word = lower(prev) || upper(prev) || lower(next) || upper(next);
            let in_case = if lower(b) {
                !upper(next)
            } else {
                upper(b) && !lower(prev)
            };
            let fits = in_word && in_case && (!matches!(b, 0xA6 | 0xA7) || vowel(prev));
            if fits {
                consonant |= matches!(b, 0x9E | 0x9F | 0xA6 | 0xA7);
                own_vowel |= matches!(b, 0x81 | 0x8D | 0x94 | 0x98 | 0x99 | 0x9A);
                strong |= match b {
                    // Uppercase Ş is not a letter in CP852, where it is ×.
                    0x9E => true,
                    // Lowercase ı is uppercase Ź in CP852, so this position in
                    // a lowercase word is Turkish; Italian ì ends a word.
                    0x8D => lower(prev) && lower(next),
                    // Uppercase İ starts a word, where CP852 has lowercase ś.
                    0x98 => !lower(prev) && !upper(prev),
                    // A word-final ğ after a vowel needs no other letter:
                    // CP852's ž in the middle of a word still needs a vowel.
                    0xA7 => !lower(next) && !upper(next),
                    // Uppercase Ğ only follows a vowel.
                    0xA6 => true,
                    _ => false,
                };
            }
            tally.add(if fits { Fit::Common } else { Fit::Unlikely });
        }
    }
    (consonant && own_vowel || strong) && tally.score() >= LEAST_TURKISH
}

/// Shift-JIS, already known to be valid: a lead byte and a trail byte, or
/// a single byte.
fn shift_jis(name: &[u8], tally: &mut Tally) {
    let mut i = 0;
    while i < name.len() {
        let b = name[i];
        if b.is_ascii() {
            i += 1;
        } else if matches!(b, 0x81..=0x9F | 0xE0..=0xFC) && i + 1 < name.len() {
            let code = u16::from_be_bytes([b, name[i + 1]]);
            tally.add(match code {
                // Punctuation, full-width letters, hiragana, katakana.
                0x8140..=0x82FF | 0x8340..=0x8396 => Fit::Common,
                // JIS level 1 kanji, the everyday ones.
                0x889F..=0x9872 => Fit::Common,
                // NEC's circled numbers, level 2 kanji, IBM's extensions.
                0x8740..=0x879F | 0x989F..=0xEAFF | 0xED40..=0xEEFF | 0xFA40..=0xFCFF => Fit::Rare,
                _ => Fit::Unlikely,
            });
            i += 2;
        } else {
            // Half-width katakana: old, but real.
            tally.add(if matches!(b, 0xA1..=0xDF) {
                Fit::Rare
            } else {
                Fit::Unlikely
            });
            i += 1;
        }
    }
}

/// The double-byte encodings whose lead bytes are 0x81 to 0xFE, already
/// known to be valid.
fn double(name: &[u8], tally: &mut Tally, fit: fn(u8, u8) -> Fit) {
    let mut i = 0;
    while i < name.len() {
        let b = name[i];
        if b.is_ascii() {
            i += 1;
        } else if matches!(b, 0x81..=0xFE) && i + 1 < name.len() {
            let t = name[i + 1];
            // GB18030's four-byte sequences: nothing GBK itself has.
            if t.is_ascii_digit() {
                tally.add(Fit::Unlikely);
                i += 4;
            } else {
                tally.add(fit(b, t));
                i += 2;
            }
        } else {
            tally.add(Fit::Unlikely);
            i += 1;
        }
    }
}

fn gbk(lead: u8, trail: u8) -> Fit {
    match (lead, trail) {
        // GB2312: punctuation and full-width forms, then its hanzi. The
        // rest is GBK's additions and user-defined areas.
        (0xA1..=0xA3 | 0xB0..=0xF7, 0xA1..=0xFE) => Fit::Common,
        _ => Fit::Unlikely,
    }
}

fn big5(lead: u8, trail: u8) -> Fit {
    match u16::from_be_bytes([lead, trail]) {
        // Symbols and full-width forms, then the frequently used hanzi.
        0xA140..=0xA3BF | 0xA440..=0xC67E => Fit::Common,
        // The less frequently used ones.
        0xC940..=0xF9D5 => Fit::Rare,
        // Hong Kong additions, user-defined areas.
        _ => Fit::Unlikely,
    }
}

fn euc_kr(lead: u8, trail: u8) -> Fit {
    match (lead, trail) {
        // Symbols and full-width forms, then the 2,350 hangul syllables.
        (0xA1..=0xA3 | 0xB0..=0xC8, 0xA1..=0xFE) => Fit::Common,
        // Hanja.
        (0xCA..=0xFD, 0xA1..=0xFE) => Fit::Rare,
        // Unified Hangul Code's additional syllables, which modern text
        // seldom needs, and the rest.
        _ => Fit::Unlikely,
    }
}

/// Hangul syllables Korean file names are mostly made of: common words,
/// particles and the syllables of loanwords such as 파일 and 프로그램.
const COMMON_HANGUL: &str = "가각간갈감강개거건검게겨견결경계고곡공과관광교구국군권규그근글금기김\
    까나날남내너넷년노놀누는니다단달담당대더데도독동되된두드들등디라락란람랑래램러런레려력련\
    렬령로록료루류르를름리린림립마만말맞매머메면명모목무문물미민바박반발방배백버번법벤변별\
    보복본부분불브비빌사산상새생서석선설성세소속송수술스습승시식신실심아안암압애야약양어언업\
    에여역연열영예오온완외요용우운울원월위유육으은을음의이인일임입있자작잘장재저적전절점정제\
    조종좌주준중즈증지직진질집차참창책처천철첨청체초촬최추축출치카캐컴케코크키타탕태터테토통\
    트티파판팀페편평포표품프피필하학한할함합항해행향허현형호화확환활회획효후휴";

/// Whether `names`, read as EUC-KR, are made of the hangul syllables Korean
/// text is mostly made of: three at least, and half of them common.
fn korean(names: &[&[u8]]) -> bool {
    let (mut syllables, mut common) = (0u32, 0u32);
    for name in names {
        let Some(text) =
            encoding_rs::EUC_KR.decode_without_bom_handling_and_without_replacement(name)
        else {
            return false;
        };
        for c in text
            .chars()
            .filter(|c| ('\u{AC00}'..='\u{D7A3}').contains(c))
        {
            syllables += 1;
            if COMMON_HANGUL.contains(c) {
                common += 1;
            }
        }
    }
    syllables >= 3 && common * 2 >= syllables
}

/// What the `names` fuzz target drives: `data` split at NUL bytes into the
/// names of one archive, of which those that are not UTF-8 go to
/// [`detect`], as `zip::units` passes them. Then every name is read in each
/// encoding, as detection or `--name-encoding` can choose. Not an API: a
/// broken invariant panics so the fuzzer sees it.
#[doc(hidden)]
pub fn fuzz(data: &[u8]) {
    let names: Vec<&[u8]> = data
        .split(|&b| b == 0)
        .filter(|n| std::str::from_utf8(n).is_err())
        .collect();
    let chosen = detect(&names);
    assert_eq!(chosen, detect(&names), "detection is not deterministic");
    let reversed: Vec<&[u8]> = names.iter().rev().copied().collect();
    assert_eq!(
        chosen,
        detect(&reversed),
        "detection depends on the order of names"
    );
    assert!(
        matches!(chosen, Cp437 | Cp857) || CANDIDATES.contains(&chosen),
        "detection chose {chosen}, which it never picks"
    );
    let count = |bytes: &[u8], b: u8| bytes.iter().filter(|&&x| x == b).count();
    for name in &names {
        for encoding in NameEncoding::ALL {
            let text = encoding.decode(name);
            // `zip::units` tells a folder by a trailing 0x2F in the raw
            // bytes, and `safe_path` splits the reading at `/` and refuses
            // `..` and NUL: none of these bytes may be part of a character,
            // or come out of one, in any encoding. 0x5C is the second byte
            // of characters such as `表`, so a reading may have fewer `\`
            // than the name has 0x5C bytes, never more.
            for b in [b'/', b'.', b':', 0] {
                assert_eq!(
                    count(text.as_bytes(), b),
                    count(name, b),
                    "{} reads {:?} with another number of {:?}",
                    encoding.name(),
                    name,
                    char::from(b)
                );
            }
            assert!(
                count(text.as_bytes(), b'\\') <= count(name, b'\\'),
                "{} reads {name:?} with a backslash it does not have",
                encoding.name()
            );
            if let Some(path) = super::safe_path(&text) {
                assert!(
                    path.components()
                        .all(|c| matches!(c, std::path::Component::Normal(_))),
                    "safe_path let {text:?} through as {path:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(encoding: &'static Encoding, s: &str) -> Vec<u8> {
        let (bytes, _, unmappable) = encoding.encode(s);
        assert!(!unmappable, "{s} in {}", encoding.name());
        bytes.into_owned()
    }

    fn detect_all(names: &[Vec<u8>]) -> NameEncoding {
        let refs: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
        detect(&refs)
    }

    #[test]
    fn names_parse_with_their_usual_spellings() {
        for e in NameEncoding::ALL {
            assert_eq!(e.name().parse::<NameEncoding>(), Ok(e));
        }
        assert_eq!("Shift_JIS".parse(), Ok(Cp932));
        assert_eq!("CP936".parse(), Ok(Gbk));
        assert_eq!("cp949".parse(), Ok(EucKr));
        assert_eq!("windows-1251".parse(), Ok(Cp1251));
        assert_eq!("IBM857".parse(), Ok(Cp857));
        assert_eq!("UTF8".parse(), Ok(Utf8));
        assert!("latin1".parse::<NameEncoding>().is_err());
    }

    #[test]
    fn each_language_is_found() {
        let cases: [(&'static Encoding, &[&str], NameEncoding); 12] = [
            (
                encoding_rs::SHIFT_JIS,
                &["日本語ファイル.txt", "資料/説明書.pdf"],
                Cp932,
            ),
            // A trail byte of 0x5C, which reads as a backslash in CP437.
            (encoding_rs::SHIFT_JIS, &["表示.txt"], Cp932),
            (encoding_rs::SHIFT_JIS, &["ファイル.txt"], Cp932),
            (
                encoding_rs::SHIFT_JIS,
                &["新しいフォルダー/写真.jpg"],
                Cp932,
            ),
            (encoding_rs::GBK, &["中文文件.txt", "文档/说明.doc"], Gbk),
            (encoding_rs::GBK, &["新建文件夹/照片.jpg"], Gbk),
            (
                encoding_rs::BIG5,
                &["中文檔案.txt", "資料夾/說明.doc"],
                Big5,
            ),
            (encoding_rs::BIG5, &["新增資料夾/照片.jpg"], Big5),
            (
                encoding_rs::EUC_KR,
                &["한국어 문서.txt", "보고서.hwp"],
                EucKr,
            ),
            (encoding_rs::EUC_KR, &["새 폴더/사진 모음.jpg"], EucKr),
            (
                encoding_rs::IBM866,
                &["Русский.txt", "Документы/отчёт.doc"],
                Cp866,
            ),
            (encoding_rs::IBM866, &["Новая папка/фото.jpg"], Cp866),
        ];
        for (encoding, names, want) in cases {
            let raw: Vec<Vec<u8>> = names.iter().map(|n| encode(encoding, n)).collect();
            assert_eq!(detect_all(&raw), want, "{names:?}");
            let decoded: Vec<String> = raw
                .iter()
                .map(|r| {
                    want.decoder()
                        .unwrap()
                        .decode_without_bom_handling(r)
                        .0
                        .into_owned()
                })
                .collect();
            assert_eq!(decoded, names);
            // The fuzz target's invariants hold on real names, so a panic
            // there is the input's doing, never the target's.
            fuzz(&raw.join(&0));
        }
    }

    /// `s` in CP857, which `encoding_rs` can't write.
    fn cp857(s: &str) -> Vec<u8> {
        s.chars()
            .map(|c| match c {
                '\0'..='\x7f' => c as u8,
                _ => 0x80 + CP857_HIGH.iter().position(|&h| h == c).unwrap() as u8,
            })
            .collect()
    }

    #[test]
    fn turkish_is_found() {
        for names in [
            &["çalışma kağıdı.txt", "günlük ödev.txt"][..],
            // Shift-JIS reads this one as `歛rk考ar.txt`.
            &["şarkılar.txt"],
            &["fotoğraflar/düğün.jpg"],
            &["İş planı.docx", "Yeni klasör/bütçe.xlsx"],
            &["DAĞ YÜRÜYÜŞÜ.TXT"],
            // Names with a letter from only one of the two groups.
            &["Şehir.txt"],
            &["dağ.txt"],
            &["sıcak.txt"],
            &["İstanbul.txt"],
            &["kadın.txt"],
        ] {
            let raw: Vec<Vec<u8>> = names.iter().map(|n| cp857(n)).collect();
            assert_eq!(detect_all(&raw), Cp857, "{names:?}");
            let decoded: Vec<String> = raw.iter().map(|r| Cp857.decode(r)).collect();
            assert_eq!(decoded, names);
            fuzz(&raw.join(&0));
        }
    }

    /// The bytes of the letters Turkish is told by are something else in
    /// other code pages.
    #[test]
    fn the_bytes_of_turkish_letters_elsewhere_are_not_turkish() {
        for name in [
            // `1º Müller` in CP437.
            &b"1\xa7 M\x81ller.txt"[..],
            // `10×15 Flügel` in CP850.
            b"10\x9e15 Fl\x81gel.txt",
            // Slovenian `račun možnost` in CP852.
            b"ra\x9fun mo\xa7nost.txt",
            // Italian `lunedì venerdì` in CP437.
            b"luned\x8d venerd\x8d.txt",
        ] {
            assert!(!turkish(&[name]), "{}", Cp857.decode(name));
        }
        // Most of its bytes are Turkish letters.
        let hong_kong = encode(encoding_rs::SHIFT_JIS, "香港ドル.txt");
        assert_eq!(detect(&[&hong_kong]), Cp932);
    }

    #[test]
    fn western_names_stay_cp437() {
        // CP437 bytes for the accented letters, which read as valid
        // characters in several of the candidates too.
        for name in [
            &b"Gr\x94\xe1e.txt"[..],
            b"caf\x82.txt",
            b"r\x82sum\x82 fran\x87ais.doc",
            b"\x8erger.txt",
        ] {
            assert_eq!(detect(&[name]), Cp437, "{}", String::from_utf8_lossy(name));
        }
    }

    #[test]
    fn too_little_to_go_on_stays_cp437() {
        // One character, valid as hiragana in CP932, as a Cyrillic pair in
        // CP866 and as accented letters in CP437.
        assert_eq!(detect(&[b"\x82\xa0.txt"]), Cp437);
        // Two hangul syllables that are hanzi in GBK too, with nothing to
        // tell which.
        let ambiguous = encode(encoding_rs::EUC_KR, "가나");
        assert_eq!(detect(&[&ambiguous]), Cp437);
        assert_eq!(detect(&[]), Cp437);
    }

    /// Detection reads every name of an archive together, so the order the
    /// central directory lists them in never changes the answer.
    fn detect_both_ways(names: &[&[u8]]) -> NameEncoding {
        let found = detect(names);
        let mut reversed = names.to_vec();
        reversed.reverse();
        assert_eq!(detect(&reversed), found, "order changed the answer");
        assert_eq!(detect(names), found, "a second look changed the answer");
        found
    }

    #[test]
    fn empty_names_stay_cp437() {
        assert_eq!(detect_both_ways(&[]), Cp437);
        assert_eq!(detect_both_ways(&[b""]), Cp437);
        assert_eq!(detect_both_ways(&[b"", b"", b""]), Cp437);
    }

    #[test]
    fn ascii_names_stay_cp437() {
        // Every candidate decodes ASCII as itself, and with nothing outside
        // it there is nothing to go on.
        assert_eq!(
            detect_both_ways(&[b"readme.txt", b"src/main.rs", b"Docs/Guide v2 (final).pdf"]),
            Cp437
        );
        assert_eq!(detect_both_ways(&[b"~$tmp\\a b.txt"]), Cp437);
    }

    #[test]
    fn utf8_names_without_the_flag_stay_cp437() {
        // UTF-8 is not one of the candidates. Its bytes are invalid in the
        // double-byte encodings or read as unlikely characters there, so
        // none of them is chosen, alone or beside a name really in CP932.
        let jp = "日本語ファイル.txt".as_bytes();
        let zh = "中文文件.txt".as_bytes();
        assert_eq!(detect_both_ways(&[jp, "資料/説明書.pdf".as_bytes()]), Cp437);
        assert_eq!(detect_both_ways(&[zh]), Cp437);
        let sjis = encode(encoding_rs::SHIFT_JIS, "資料/説明書.pdf");
        assert_eq!(detect_both_ways(&[jp, &sjis]), Cp437);
        assert_eq!(detect_both_ways(&[zh, b"readme.txt", &sjis]), Cp437);
    }

    #[test]
    fn shift_jis_and_gbk_close_together_stay_cp437() {
        // Lead bytes 0xE4 to 0xE6 with trail bytes from 0xA1 are level 2
        // kanji in Shift-JIS and GB2312 hanzi in GBK; 0x88A0 is a level 1
        // kanji in Shift-JIS and one of GBK's additions. The ASCII between
        // them keeps CP866 from reading the bytes as Russian words.
        // GBK scores 0.75 and Shift-JIS 0.625, inside the lead GBK needs.
        let near = b"x\xe4\xa1x\xe5\xa2x\xe6\xa3x\x88\xa0x.txt";
        assert_eq!(
            score(Gbk, &[near]).unwrap().score(),
            0.75,
            "GBK must be strong on its own for this to test the tie"
        );
        assert!(
            score(Gbk, &[near]).unwrap().score() - score(Cp932, &[near]).unwrap().score()
                < LEAD_OVER_OTHERS
        );
        assert_eq!(detect_both_ways(&[near]), Cp437);
        // Without the Shift-JIS kanji GBK leads by 0.5 and is chosen.
        let clear = b"x\xe4\xa1x\xe5\xa2x\xe6\xa3x.txt";
        assert_eq!(detect_both_ways(&[clear]), Gbk);
        // And split over two names the tie is the same.
        assert_eq!(
            detect_both_ways(&[&b"x\xe4\xa1x\xe5\xa2x.txt"[..], b"x\xe6\xa3x\x88\xa0x.txt"]),
            Cp437
        );
    }
}

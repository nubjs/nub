//! `String.prototype.localeCompare(…, 'en')`, the order npm sorts every
//! object key of a lockfile in and takes linked directories in, and pnpm sorts
//! its keys in: the Unicode Collation Algorithm over CLDR's root order, which
//! `en` does not tailor, as Node's ICU applies it.
//!
//! Strings compare by their collation elements' primary weights, then by
//! their secondary weights (accents), then by their tertiary weights (case and
//! letter variants). A string is decomposed (NFD) first, so an accented letter
//! is its base letter followed by a combining mark that weighs at the
//! secondary level alone. The tables reproduce ICU's order, as Node 26 (ICU
//! 79.1) sorts, for space, punctuation and symbols, ASCII digits, Latin, Greek,
//! Cyrillic, Hangul and Kana. Han sorts by code point where ICU sorts by
//! radical and stroke, which orders about one pair of common ideographs in
//! 450 differently; any other script sorts in ICU's script order, by code
//! point within it.

use std::cmp::Ordering;

pub fn locale_compare(left: &str, right: &str) -> Ordering {
    if left.is_ascii() && right.is_ascii() {
        return ascii_order(left, right);
    }
    let (l, r) = (elements(left), elements(right));
    weights(&l, |e| e.primary)
        .cmp(weights(&r, |e| e.primary))
        .then_with(|| weights(&l, |e| e.secondary.into()).cmp(weights(&r, |e| e.secondary.into())))
        .then_with(|| weights(&l, |e| e.tertiary.into()).cmp(weights(&r, |e| e.tertiary.into())))
        // Strings ICU holds equal still get one order.
        .then_with(|| right.cmp(left))
}

/// [`locale_compare`]'s levels for two ASCII strings, where each character
/// is one element and only letters have a case: the primary weights compare
/// byte by byte, and between strings equal but for case the first lowercase
/// letter of the two sorts first.
fn ascii_order(left: &str, right: &str) -> Ordering {
    fn primaries(s: &str) -> impl Iterator<Item = u8> + '_ {
        s.bytes()
            .map(|byte| ASCII_PRIMARY[usize::from(byte & 0x7f)])
            .filter(|weight| *weight != 0)
    }
    primaries(left)
        .cmp(primaries(right))
        .then_with(|| right.cmp(left))
}

/// Each ASCII byte's primary weight, as [`push`] gives it, in a byte:
/// [`VARIABLE`]'s groups, then digits, then letters; a control weighs
/// nothing.
const ASCII_PRIMARY: [u8; 128] = {
    let mut table = [0u8; 128];
    let mut next = 1u8;
    let mut group = 0;
    while group < VARIABLE.len() {
        let first = VARIABLE[group].as_bytes()[0];
        if first < 0x80 {
            table[first as usize] = next;
            next += 1;
        }
        group += 1;
    }
    let mut byte = b'0';
    while byte <= b'9' {
        table[byte as usize] = next;
        next += 1;
        byte += 1;
    }
    let mut letter = b'a';
    while letter <= b'z' {
        table[letter as usize] = next;
        table[letter.to_ascii_uppercase() as usize] = next;
        next += 1;
        letter += 1;
    }
    table
};

#[derive(Clone, Copy)]
struct Element {
    primary: u32,
    secondary: u16,
    tertiary: u8,
}

fn weights(elements: &[Element], level: impl Fn(&Element) -> u32) -> impl Iterator<Item = u32> {
    elements.iter().map(level).filter(|weight| *weight != 0)
}

/// The secondary weight of a letter with no mark.
const COMMON: u16 = 5;
/// A secondary weight above every combining diacritic's, as ICU gives `ð`,
/// `ß`'s second `s` and their kind.
const SPECIAL: u16 = 0x200;
const LOWER: u8 = 2;
const COMPAT: u8 = 4;
const UPPER: u8 = 8;
const COMPAT_UPPER: u8 = 10;
/// Greek final sigma, which ICU puts after the capital.
const FINAL: u8 = 0x19;

// Each band holds every code point, so a script sorting by code point fits.
const VARIABLE_BAND: u32 = 0x0100_0000;
/// Symbols the tables leave out, after those they hold.
const SYMBOL_BAND: u32 = 0x0180_0000;
const DIGIT_BAND: u32 = 0x0200_0000;
const LATIN_BAND: u32 = 0x0300_0000;
const GREEK_BAND: u32 = 0x0400_0000;
const CYRILLIC_BAND: u32 = 0x0500_0000;
const SCRIPT_BAND: u32 = 0x0600_0000;
const HANGUL_BAND: u32 = 0x0700_0000;
const KANA_BAND: u32 = 0x0800_0000;
const HAN_BAND: u32 = 0x0900_0000;
const OTHER_BAND: u32 = 0x0a00_0000;

/// Space, punctuation and symbols in ICU's order, one group per primary
/// weight; a group's later characters are tertiary variants of its first.
const VARIABLE: &[&str] = &[
    "\u{20}\u{3000}\u{a0}",
    "\u{203e}",
    "_",
    "\u{2017}",
    "-\u{ff0d}",
    "\u{2010}\u{2011}",
    "\u{2012}",
    "\u{2013}",
    "\u{2014}",
    "\u{2015}",
    "\u{2053}",
    "\u{30fb}",
    ",\u{ff0c}",
    "\u{3001}",
    ";",
    "\u{204f}",
    ":",
    "!\u{ff01}",
    "\u{203c}",
    "\u{2049}",
    "\u{a1}",
    "?",
    "\u{2048}",
    "\u{2047}",
    "\u{bf}",
    "\u{203d}",
    ".\u{ff0e}\u{2024}",
    "\u{2025}",
    "\u{2026}",
    "\u{3002}",
    "\u{b7}",
    "\u{2055}",
    "\u{2056}",
    "\u{2058}",
    "\u{2059}",
    "\u{205a}",
    "\u{205b}",
    "\u{205c}",
    "\u{205d}",
    "\u{205e}",
    "'\u{ff07}\u{2018}\u{2019}\u{201a}\u{201b}",
    "\u{2039}",
    "\u{203a}",
    "\"\u{ff02}\u{201c}\u{201d}\u{201e}\u{201f}",
    "\u{ab}",
    "\u{bb}",
    "(\u{ff08}",
    ")\u{ff09}",
    "[",
    "]",
    "{",
    "}",
    "\u{2045}",
    "\u{2046}",
    "\u{3008}",
    "\u{3009}",
    "\u{300a}",
    "\u{300b}",
    "\u{300c}",
    "\u{300d}",
    "\u{300e}",
    "\u{300f}",
    "\u{3010}",
    "\u{3011}",
    "\u{2016}",
    "\u{a7}",
    "\u{b6}",
    "\u{204b}",
    "@",
    "*\u{ff0a}",
    "\u{204e}",
    "\u{2051}",
    "/\u{ff0f}",
    "\\",
    "&\u{ff06}",
    "\u{204a}",
    "#\u{ff03}",
    "%\u{ff05}",
    "\u{2030}",
    "\u{2031}",
    "\u{2020}",
    "\u{2021}",
    "\u{2022}",
    "\u{2023}",
    "\u{2027}",
    "\u{2043}",
    "\u{204c}",
    "\u{204d}",
    "\u{2032}",
    "\u{2033}",
    "\u{2034}",
    "\u{2057}",
    "\u{2035}",
    "\u{2036}",
    "\u{2037}",
    "\u{3003}",
    "\u{2038}",
    "\u{203b}",
    "\u{203f}",
    "\u{2054}",
    "\u{2040}",
    "\u{2050}",
    "\u{2041}",
    "\u{2042}",
    "`",
    "\u{b4}",
    "^",
    "\u{af}",
    "\u{a8}",
    "\u{b8}",
    "\u{b0}",
    "\u{a9}",
    "\u{ae}",
    "+\u{ff0b}",
    "\u{b1}",
    "\u{f7}",
    "\u{d7}",
    "<",
    "=",
    ">",
    "\u{ac}",
    "|",
    "\u{a6}",
    "~",
    "\u{2052}",
    "\u{2044}",
    "\u{a4}",
    "\u{a2}",
    "$\u{ff04}",
    "\u{a3}",
    "\u{a5}",
    "\u{20a0}",
    "\u{20a1}",
    "\u{20a2}",
    "\u{20a3}",
    "\u{20a4}",
    "\u{20a5}",
    "\u{20a6}",
    "\u{20a9}",
    "\u{20aa}",
    "\u{20ab}",
    "\u{20ac}",
    "\u{20ad}",
    "\u{20ae}",
    "\u{20af}",
    "\u{20b0}",
    "\u{20b1}",
    "\u{20b2}",
    "\u{20b3}",
    "\u{20b4}",
    "\u{20b5}",
    "\u{20b6}",
    "\u{20b7}",
    "\u{20b8}",
    "\u{20b9}",
    "\u{20ba}",
    "\u{20bb}",
    "\u{20bc}",
    "\u{20bd}",
    "\u{20be}",
    "\u{20bf}",
    "\u{20c0}",
];

/// Combining diacritics in ICU's order of their secondary weights, the
/// characters of one group weighing the same.
const MARKS: &[&str] = &[
    "\u{332}",
    "\u{313}",
    "\u{314}",
    "\u{301}",
    "\u{300}",
    "\u{306}",
    "\u{302}",
    "\u{30c}",
    "\u{30a}",
    "\u{342}",
    "\u{308}",
    "\u{30b}",
    "\u{303}",
    "\u{307}",
    "\u{338}",
    "\u{327}",
    "\u{328}",
    "\u{304}",
    "\u{30d}\u{30e}\u{312}\u{315}\u{31a}\u{33d}\u{33e}\u{33f}\u{346}\u{34a}\u{34b}\u{34c}\u{350}\u{351}\u{352}\u{357}\u{35b}\u{35d}\u{35e}",
    "\u{316}\u{317}\u{318}\u{319}\u{31c}\u{31d}\u{31e}\u{31f}\u{320}\u{329}\u{32a}\u{32b}\u{32c}\u{32f}\u{333}\u{33a}\u{33b}\u{33c}\u{347}\u{348}\u{349}\u{34d}\u{34e}\u{353}\u{354}\u{355}\u{356}\u{359}\u{35a}\u{35c}\u{35f}\u{362}",
    "\u{336}\u{337}",
    "\u{335}",
    "\u{305}",
    "\u{309}",
    "\u{30f}",
    "\u{310}",
    "\u{311}",
    "\u{31b}",
    "\u{321}",
    "\u{322}",
    "\u{323}",
    "\u{324}",
    "\u{325}",
    "\u{326}",
    "\u{32d}",
    "\u{32e}",
    "\u{330}",
    "\u{331}",
    "\u{334}",
    "\u{339}",
    "\u{345}",
    "\u{358}",
    "\u{360}",
    "\u{361}",
    "\u{363}",
    "\u{368}",
    "\u{369}",
    "\u{364}",
    "\u{36a}",
    "\u{365}",
    "\u{36b}",
    "\u{366}",
    "\u{36c}",
    "\u{36d}",
    "\u{367}",
    "\u{36e}",
    "\u{36f}",
];

/// Latin letters that no mark decomposes, by primary weight; a capital weighs
/// as its lowercase letter.
const LATIN: &str = "aẚⱥɐɑɒbʙƀɓƃcȼƈɕdʥʤɖɗƌȡẟeɇǝəɛɘɚɜɝɞʚɤfʩƒgɡɢǥɠʛɣƣhʜƕɦɧiıɪɨɩjȷɉʝɟʄkƙʞlʟƚɫɬɭȴɮƛʎmɱnɴɲƞɳȵŋoɶɔɵɷȣpƥɸqʠɋĸrʀɍɹɺɻɼɽɾɿʁsʂȿẜẝʃƪʅʆtʨʧŧⱦƫƭʈȶʇuʉɥʮʯɯɰʊvʋỽʌwʍxyʏɏƴỿȝzƶȥʐʑɀʒƹƺʓþƿƻƨƽƅʔɂŉʕʡʢʖǀǁǂǃʗʘʬʭ";
const GREEK: &str = "αβγδεϝͷϛζͱηθιϳκϗλμνξοπϻϟϙρϼσͼͻͽτυφχψωϡͳϸϣϥϧϩϫϭϯ";
const CYRILLIC: &str = "аәӕбвгғӻҕӷдԁђԃҙеєжԫҗзԅԑѕӡԇиҋійјкқӄҡҟҝԟԛлӆԯԓԡљԉԕмӎнԩӊңӈԣҥњԋоөпԥҧҁрҏԗсԍҫтԏҭћуүұѹфхӽӿҳһԧѡѿѽѻцҵчԭҷӌҹҽҿџшщъыьҍѣэюяԙѥѧѫѩѭѯѱѳѵҩԝӏ";

/// A letter ICU weighs as another letter plus a secondary weight: a mark
/// above, or `None` for [`SPECIAL`].
const SECONDARY_VARIANTS: &[(char, char, Option<char>)] = &[
    ('ð', 'd', None),
    ('đ', 'd', Some('\u{335}')),
    ('ħ', 'h', Some('\u{335}')),
    ('ł', 'l', Some('\u{335}')),
    ('ŀ', 'l', None),
    ('ø', 'o', Some('\u{338}')),
    ('ſ', 's', None),
    ('ґ', 'г', None),
];

/// A letter ICU weighs as a sequence of others, with [`SPECIAL`] after the
/// first where it says `true`.
const EXPANSIONS: &[(char, &str, bool)] = &[
    ('æ', "ae", true),
    ('œ', "oe", true),
    ('ß', "ss", true),
    ('ĳ', "ij", false),
    ('ǆ', "dz\u{30c}", false),
    ('ǉ', "lj", false),
    ('ǌ', "nj", false),
    ('ǳ', "dz", false),
    ('ƍ', "zw", false),
    ('ƾ', "ts", false),
    ('ȸ', "db", false),
    ('ȹ', "qp", false),
    ('ʣ', "dz", false),
    ('ʦ', "ts", false),
    ('ʪ', "ls", false),
    ('ʫ', "lz", false),
    ('ỻ', "ll", false),
];

/// A letter ICU weighs as another with a tertiary weight of its own.
const TERTIARY_VARIANTS: &[(char, char, u8)] = &[
    ('ª', 'a', COMPAT),
    ('º', 'o', COMPAT),
    ('ς', 'σ', FINAL),
    ('ϐ', 'β', COMPAT),
    ('ϑ', 'θ', COMPAT),
    ('ϕ', 'φ', COMPAT),
    ('ϖ', 'π', COMPAT),
    ('ϰ', 'κ', COMPAT),
    ('ϱ', 'ρ', COMPAT),
    ('ϲ', 'σ', COMPAT),
    ('ϵ', 'ε', COMPAT),
    ('ͺ', 'ι', COMPAT),
    ('ϒ', 'υ', COMPAT_UPPER),
];

/// Scripts after Cyrillic in ICU's order, each sorting by code point.
const SCRIPTS: &[(u32, u32)] = &[
    (0x2c80, 0x2cff), // Coptic
    (0x2c00, 0x2c5f), // Glagolitic
    (0x10a0, 0x10ff), // Georgian
    (0x1c90, 0x1cbf),
    (0x2d00, 0x2d2f),
    (0x0530, 0x058f), // Armenian
    (0x0590, 0x05ff), // Hebrew
    (0x0600, 0x06ff), // Arabic
    (0x0750, 0x077f),
    (0x08a0, 0x08ff),
    (0x0700, 0x074f), // Syriac
    (0x0780, 0x07bf), // Thaana
    (0x1200, 0x139f), // Ethiopic
    (0x0900, 0x097f), // Devanagari
    (0x0980, 0x09ff), // Bengali
    (0x0a00, 0x0a7f), // Gurmukhi
    (0x0a80, 0x0aff), // Gujarati
    (0x0b00, 0x0b7f), // Oriya
    (0x0b80, 0x0bff), // Tamil
    (0x0c00, 0x0c7f), // Telugu
    (0x0c80, 0x0cff), // Kannada
    (0x0d00, 0x0d7f), // Malayalam
    (0x0d80, 0x0dff), // Sinhala
    (0x0e00, 0x0e7f), // Thai
    (0x0e80, 0x0eff), // Lao
    (0x0f00, 0x0fff), // Tibetan
    (0x1000, 0x109f), // Myanmar
    (0x1780, 0x17ff), // Khmer
    (0x1800, 0x18af), // Mongolian
    (0x13a0, 0x13ff), // Cherokee
    (0x1680, 0x169f), // Ogham
    (0x16a0, 0x16ff), // Runic
];

fn rank(table: &str, letter: char) -> Option<u32> {
    table.chars().position(|c| c == letter).map(|i| i as u32)
}

fn lowercase(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

fn mark_weight(mark: char) -> Option<u16> {
    MARKS
        .iter()
        .position(|group| group.contains(mark))
        .map(|i| 0x10 + i as u16)
}

fn elements(s: &str) -> Vec<Element> {
    let chars: Vec<char> = icu_normalizer::DecomposingNormalizerBorrowed::new_nfd()
        .normalize_iter(s.chars())
        .collect();
    let mut out = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        // ICU weighs `и` with a breve as `й`, a letter of its own.
        if lowercase(c) == 'и' && chars.get(i) == Some(&'\u{306}') {
            i += 1;
            let tertiary = if c == 'и' { LOWER } else { UPPER };
            out.push(letter(CYRILLIC_BAND, rank(CYRILLIC, 'й'), tertiary));
            continue;
        }
        push(c, &mut out);
    }
    out
}

fn letter(band: u32, rank: Option<u32>, tertiary: u8) -> Element {
    Element {
        primary: band + rank.unwrap_or_default(),
        secondary: COMMON,
        tertiary,
    }
}

fn secondary(weight: u16, tertiary: u8) -> Element {
    Element {
        primary: 0,
        secondary: weight,
        tertiary,
    }
}

/// The primary weight of a letter of the base Latin, Greek or Cyrillic tables.
fn alphabet(c: char) -> Option<u32> {
    rank(LATIN, c)
        .map(|r| LATIN_BAND + r)
        .or_else(|| rank(GREEK, c).map(|r| GREEK_BAND + r))
        .or_else(|| rank(CYRILLIC, c).map(|r| CYRILLIC_BAND + r))
}

fn push(c: char, out: &mut Vec<Element>) {
    let cp = c as u32;
    let lower = lowercase(c);
    let case = if lower == c { LOWER } else { UPPER };
    // Controls and format characters weigh nothing.
    if c.is_control() || matches!(cp, 0xad | 0x34f | 0x200b..=0x200f | 0x2060..=0x2064 | 0xfeff) {
        return;
    }
    if let Some(weight) = mark_weight(c) {
        out.push(secondary(weight, LOWER));
        return;
    }
    if matches!(cp, 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0x20d0..=0x20ff | 0xfe20..=0xfe2f) {
        out.push(secondary(0x100 + (cp & 0xff) as u16, LOWER));
        return;
    }
    // Kana voicing marks.
    if matches!(cp, 0x3099 | 0x309a) {
        out.push(secondary(0x180 + (cp - 0x3099) as u16, LOWER));
        return;
    }
    if let Some((rank, variant)) = VARIABLE
        .iter()
        .enumerate()
        .find_map(|(rank, group)| Some((rank, group.chars().position(|v| v == c)?)))
    {
        let tertiary = if variant == 0 {
            LOWER
        } else {
            3 + variant as u8
        };
        out.push(letter(VARIABLE_BAND, Some(rank as u32 + 1), tertiary));
        return;
    }
    if c.is_ascii_digit() {
        out.push(letter(DIGIT_BAND, Some(cp - u32::from(b'0')), LOWER));
        return;
    }
    if let Some(&(_, base, mark)) = SECONDARY_VARIANTS.iter().find(|(v, ..)| *v == lower) {
        out.push(letter(0, alphabet(base), case));
        out.push(secondary(
            mark.and_then(mark_weight).unwrap_or(SPECIAL),
            case,
        ));
        return;
    }
    if let Some(&(_, letters, special)) = EXPANSIONS.iter().find(|(e, ..)| *e == lower) {
        let tertiary = if case == UPPER { COMPAT_UPPER } else { COMPAT };
        for (k, part) in letters.chars().enumerate() {
            match mark_weight(part) {
                Some(weight) => out.push(secondary(weight, tertiary)),
                None => out.push(letter(0, alphabet(part), tertiary)),
            }
            if special && k == 0 {
                out.push(secondary(SPECIAL, tertiary));
            }
        }
        return;
    }
    if let Some(&(_, base, tertiary)) = TERTIARY_VARIANTS.iter().find(|(v, ..)| *v == lower) {
        out.push(letter(0, alphabet(base), tertiary));
        return;
    }
    if let Some(primary) = alphabet(lower) {
        out.push(letter(primary, None, case));
        return;
    }
    // Kana: a katakana weighs as its hiragana and a small kana as its full
    // size, apart at the tertiary level, small hiragana first.
    if matches!(cp, 0x3041..=0x3096 | 0x30a1..=0x30fa) {
        let katakana = cp >= 0x30a1;
        let hiragana = if katakana { cp - 0x60 } else { cp };
        let small = matches!(
            hiragana,
            0x3041 | 0x3043 | 0x3045 | 0x3047 | 0x3049 | 0x3063 | 0x3083 | 0x3085 | 0x3087 | 0x308e
        ) || matches!(cp, 0x3095 | 0x3096 | 0x30f5 | 0x30f6);
        let full = match hiragana {
            0x3095 => 0x304b,
            0x3096 => 0x3051,
            h if small => h + 1,
            h => h,
        };
        let tertiary = match (katakana, small) {
            (false, true) => 0x0d,
            (false, false) => 0x0e,
            (true, true) => 0x0f,
            (true, false) => 0x11,
        };
        out.push(letter(KANA_BAND, Some(full), tertiary));
        return;
    }
    // The prolonged sound mark and iteration marks, before every kana.
    if matches!(cp, 0x30fc | 0x309d | 0x309e | 0x30fd | 0x30fe) {
        out.push(letter(KANA_BAND, None, LOWER));
        return;
    }
    // Hangul syllables arrive decomposed into their jamo.
    if matches!(cp, 0x1100..=0x11ff | 0x3130..=0x318f) {
        out.push(letter(HANGUL_BAND, Some(cp), LOWER));
        return;
    }
    // The unified ideographs before extension A, before the later extensions.
    let han_block = match cp {
        0x4e00..=0x9fff | 0xf900..=0xfaff => Some(0),
        0x3400..=0x4dbf => Some(1),
        0x20000..=0x3ffff => Some(2),
        _ => None,
    };
    if let Some(block) = han_block {
        out.push(letter(HAN_BAND + block * 0x0020_0000, Some(cp), LOWER));
        return;
    }
    if let Some(script) = SCRIPTS
        .iter()
        .position(|(start, end)| (*start..=*end).contains(&cp))
    {
        let offset = cp - SCRIPTS[script].0;
        out.push(letter(
            SCRIPT_BAND + script as u32 * 0x1000,
            Some(offset),
            LOWER,
        ));
        return;
    }
    if c.is_alphabetic() {
        out.push(letter(OTHER_BAND, Some(lower as u32), case));
    } else {
        out.push(letter(SYMBOL_BAND, Some(cp), LOWER));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_compare_orders_ascii_as_node_does() {
        // Every printable ASCII character, sorted with `localeCompare(b, "en")`
        // under Node 26.
        let node = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789aAbBcCdDeEfFgGhHiIjJkKlLmMnNoOpPqQrRsStTuUvVwWxXyYzZ";
        let mut chars: Vec<String> = (32u8..127).map(|byte| (byte as char).to_string()).collect();
        chars.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(chars.concat(), node);
    }

    #[test]
    fn locale_compare_matches_node() {
        // `Array.prototype.sort` with `localeCompare`, run under Node 26.
        let sorted = [
            "_x",
            "-x",
            ".x",
            "@a/b",
            "@x",
            "/x",
            "0x",
            "7zip",
            "a_b",
            "a-b",
            "a.b",
            "a@b",
            "a/b",
            "a1",
            "A1",
            "ab",
            "ax",
            "Ax",
            "foo",
            "foo_bar",
            "foo-bar",
            "foo.bar",
            "foo1",
            "foobar",
            "jsonstream",
            "JSONStream",
        ];
        for pair in sorted.windows(2) {
            assert!(
                locale_compare(pair[0], pair[1]).is_lt(),
                "{} must sort before {}",
                pair[0],
                pair[1]
            );
        }
    }

    /// Directory names in many languages, as `[...names].sort(new
    /// Intl.Collator("en").compare)` orders them under Node 26.13 (ICU 79.1),
    /// which holds no two of them equal.
    #[test]
    fn locale_compare_orders_directory_names_in_every_script_as_node_does() {
        let node: Vec<String> =
            serde_json::from_str(include_str!("../tests/fixtures/collation-node.json")).unwrap();
        let mut sorted = node.clone();
        sorted.reverse();
        sorted.sort_by(|a, b| locale_compare(a, b));
        let misplaced: Vec<(&String, &String)> = node
            .iter()
            .zip(&sorted)
            .filter(|(want, got)| want != got)
            .collect();
        assert!(
            misplaced.is_empty(),
            "{} of {} names sort elsewhere than Node puts them, first (Node's, ours): {:?}",
            misplaced.len(),
            node.len(),
            &misplaced[..misplaced.len().min(8)]
        );
    }

    /// The ASCII shortcut orders as the elements do.
    #[test]
    fn ascii_shortcut_agrees_with_the_collation_elements() {
        let alphabet: Vec<char> = (32u8..127).map(char::from).collect();
        let strings: Vec<String> = alphabet
            .iter()
            .flat_map(|a| ["a", "A", "-", "1", ""].map(|b| format!("{a}{b}")))
            .collect();
        for left in &strings {
            for right in &strings {
                let (l, r) = (elements(left), elements(right));
                let by_elements = weights(&l, |e| e.primary)
                    .cmp(weights(&r, |e| e.primary))
                    .then_with(|| {
                        weights(&l, |e| e.tertiary.into()).cmp(weights(&r, |e| e.tertiary.into()))
                    })
                    .then_with(|| right.cmp(left));
                assert_eq!(
                    ascii_order(left, right),
                    by_elements,
                    "{left:?} against {right:?}"
                );
            }
        }
    }
}

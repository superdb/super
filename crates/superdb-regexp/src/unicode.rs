//! Case mapping, case folding, and the category and script tables that
//! [`syntax`](crate::syntax) builds `\p{...}` classes from, with the
//! semantics of Go's `unicode` package on the data of the ICU4X crates.
//! Results differ from Go's only for characters added to Unicode since
//! Go's version of it.  The runtime's upper and lower functions use it too.

use std::sync::LazyLock;

use icu_casemap::{CaseMapper, CaseMapperBorrowed};
use icu_properties::props::{
    ChangesWhenCasefolded, ChangesWhenCasemapped, GeneralCategory, GeneralCategoryGroup, Script,
};
use icu_properties::{
    CodePointMapData, CodePointMapDataBorrowed, CodePointSetData, PropertyNamesLong, PropertyParser,
};

/// Go's `unicode.MaxRune`.
pub const MAX_RUNE: u32 = 0x10FFFF;

const CASE_MAPPER: CaseMapperBorrowed<'static> = CaseMapper::new();
const CATEGORIES: CodePointMapDataBorrowed<'static, GeneralCategory> = CodePointMapData::new();
const SCRIPTS: CodePointMapDataBorrowed<'static, Script> = CodePointMapData::new();

/// Go's `unicode.ToUpper`.
pub fn to_upper(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_uppercase();
    }
    CASE_MAPPER.simple_uppercase(c)
}

/// Go's `unicode.ToLower`.
pub fn to_lower(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    CASE_MAPPER.simple_lowercase(c)
}

/// Each code point whose case-fold orbit isn't just itself, and the next
/// one in its orbit, in increasing order.
static FOLDS: LazyLock<Vec<(u32, u32)>> = LazyLock::new(|| {
    let mut folds: Vec<(char, u32)> = [
        CodePointSetData::new::<ChangesWhenCasemapped>(),
        CodePointSetData::new::<ChangesWhenCasefolded>(),
    ]
    .iter()
    .flat_map(|set| set.iter_ranges())
    .flatten()
    .filter_map(char::from_u32)
    .map(|c| (CASE_MAPPER.simple_fold(c), u32::from(c)))
    .collect();
    folds.sort_unstable();
    folds.dedup();
    let mut next: Vec<(u32, u32)> = folds
        .chunk_by(|a, b| a.0 == b.0)
        .filter(|orbit| orbit.len() > 1)
        .flat_map(|orbit| {
            let following = orbit.iter().cycle().skip(1);
            orbit.iter().zip(following).map(|(r, f)| (r.1, f.1))
        })
        .collect();
    next.sort_unstable();
    next
});

/// Go's `unicode.SimpleFold`: the next code point in `r`'s case-fold
/// orbit (the smallest one greater than `r`, else the smallest).
pub fn simple_fold(r: u32) -> u32 {
    match FOLDS.binary_search_by_key(&r, |f| f.0) {
        Ok(i) => FOLDS[i].1,
        Err(_) => r,
    }
}

/// Calls `f` on each code point in `lo..=hi` whose case-fold orbit isn't
/// just itself, in increasing order.
pub fn for_each_folding(lo: u32, hi: u32, f: impl FnMut(u32)) {
    FOLDS[FOLDS.partition_point(|f| f.0 < lo)..]
        .iter()
        .map(|f| f.0)
        .take_while(|&r| r <= hi)
        .for_each(f);
}

fn in_categories(c: char, group: GeneralCategoryGroup) -> bool {
    group.contains(CATEGORIES.get(c))
}

/// Go's `unicode.IsLetter`.
pub fn is_letter(c: char) -> bool {
    in_categories(c, GeneralCategoryGroup::Letter)
}

/// Go's `unicode.IsDigit`.
pub fn is_digit(c: char) -> bool {
    in_categories(c, GeneralCategoryGroup::DecimalNumber)
}

/// Go's `unicode.IsPrint`: letters, marks, numbers, punctuation,
/// symbols, and the ASCII space (U+0020) but no other space.
pub fn is_print(c: char) -> bool {
    const NOT_PRINT: GeneralCategoryGroup =
        GeneralCategoryGroup::Other.union(GeneralCategoryGroup::Separator);
    match c {
        ' '..='~' => true,
        '\0'..='\x7f' => false,
        _ => !in_categories(c, NOT_PRINT),
    }
}

/// Go's `unicode.IsSpace`.
pub fn is_space(c: char) -> bool {
    match c as u32 {
        0x09..=0x0d | 0x20 | 0x85 | 0xa0 => true,
        u if u < 0x100 => false,
        _ => in_categories(c, GeneralCategoryGroup::Separator),
    }
}

/// A set of code points that `\p{...}` names.
#[derive(Clone, Copy, Debug)]
pub enum Table {
    Ascii,
    Categories(GeneralCategoryGroup),
    Script(Script),
}

/// The code points of `table` as sorted, disjoint, non-adjacent ranges.
pub fn table_ranges(table: Table) -> Vec<(u32, u32)> {
    let pair = |r: std::ops::RangeInclusive<u32>| (*r.start(), *r.end());
    match table {
        Table::Ascii => vec![(0, 0x7F)],
        Table::Categories(group) => CATEGORIES.iter_ranges_for_group(group).map(pair).collect(),
        Table::Script(script) => SCRIPTS.iter_ranges_for_value(script).map(pair).collect(),
    }
}

/// What Go's `regexp/syntax` `unicodeTable` returns for the canonical
/// name `name`: the table, and whether case folding adds the case-fold
/// orbits of its code points.
pub fn unicode_class(name: &str) -> Option<(Table, bool)> {
    // The parsers ignore white space, which Go doesn't.
    if !name.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let group = match name {
        "Any" => Some(GeneralCategoryGroup::all()),
        "Ascii" => return Some((Table::Ascii, true)),
        "Assigned" => Some(GeneralCategoryGroup::Unassigned.complement()),
        _ => PropertyParser::<GeneralCategoryGroup>::new().get_loose(name),
    };
    if let Some(group) = group {
        // Go has no FoldCategory["LC"].
        let fold = group != GeneralCategoryGroup::CasedLetter;
        return Some((Table::Categories(group), fold));
    }
    let script = PropertyParser::<Script>::new().get_loose(name)?;
    // Go has only the long names of the scripts that have characters.
    let long = PropertyNamesLong::<Script>::new().get(script)?;
    let known = long.replace('_', "").eq_ignore_ascii_case(name)
        && script != Script::Unknown
        && SCRIPTS.iter_ranges_for_value(script).next().is_some();
    known.then_some((Table::Script(script), true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up(s: &str) -> String {
        s.chars().map(to_upper).collect()
    }

    fn low(s: &str) -> String {
        s.chars().map(to_lower).collect()
    }

    #[test]
    fn case_mapping() {
        // Each character maps to one character, unlike in Rust's standard
        // library.
        assert_eq!(up("straße ŉ ᾀ ﬁ"), "STRAßE ŉ ᾈ ﬁ");
        assert_eq!(low("İSTANBUL ΣΑΣ"), "istanbul σασ");
        for (l, u) in [
            ('\u{0264}', '\u{A7CB}'),
            ('\u{A7CD}', '\u{A7CC}'),
            ('\u{A7DB}', '\u{A7DA}'),
            ('\u{019B}', '\u{A7DC}'),
            ('\u{1F80}', '\u{1F88}'),
            // New in Unicode 18.
            ('\u{0277}', '\u{A7DD}'),
        ] {
            assert_eq!(to_upper(l), u, "{l}");
            assert_eq!(to_lower(u), l, "{u}");
        }
        assert_eq!(to_upper('\u{10FFFF}'), '\u{10FFFF}');
    }

    #[test]
    fn folding() {
        let orbit = |r: u32| {
            let mut v = vec![r];
            let mut f = simple_fold(r);
            while f != r {
                v.push(f);
                f = simple_fold(f);
            }
            v
        };
        assert_eq!(orbit('k' as u32), ['k' as u32, 0x212A, 'K' as u32]);
        assert_eq!(orbit('s' as u32), ['s' as u32, 0x17F, 'S' as u32]);
        // U+1DF95 is new in Unicode 18.
        assert_eq!(orbit(0x1E9E), [0x1E9E, 0x1DF95, 0xDF]);
        assert_eq!(orbit(0xA7CB), [0xA7CB, 0x264]);
        assert_eq!(orbit(0xA7D3), [0xA7D3, 0xA7D2]);
        assert_eq!(orbit('1' as u32), ['1' as u32]);
        assert_eq!(simple_fold(MAX_RUNE + 1), MAX_RUNE + 1);
        // FOLDS has every code point that folds.
        let mut orbits = std::collections::BTreeMap::<char, Vec<u32>>::new();
        for c in '\0'..=char::MAX {
            let orbit = orbits.entry(CASE_MAPPER.simple_fold(c)).or_default();
            orbit.push(c as u32);
        }
        let mut want: Vec<u32> = orbits
            .into_values()
            .filter(|o| o.len() > 1)
            .flatten()
            .collect();
        want.sort_unstable();
        let mut found = Vec::new();
        for_each_folding(0, MAX_RUNE, |r| found.push(r));
        assert_eq!(found, want);
        // Within the parser's MIN_FOLD..=MAX_FOLD.
        assert!(found.first() == Some(&0x41) && found.last() == Some(&0x1E943));
        let mut part = Vec::new();
        for_each_folding(0x4B, 0x17F, |r| part.push(r));
        let want: Vec<u32> = want
            .into_iter()
            .filter(|r| (0x4B..=0x17F).contains(r))
            .collect();
        assert_eq!(part, want);
    }

    #[test]
    fn classes() {
        assert!(is_letter('é') && !is_letter('1') && is_digit('١') && !is_digit('²'));
        assert!(is_print('é') && !is_print('\u{a0}') && !is_print('\u{ad}'));
        assert!(is_space('\u{3000}') && !is_space('\u{200b}'));
        let ranges = |name| table_ranges(unicode_class(name).expect(name).0);
        assert_eq!(ranges("Latin")[0], (0x41, 0x5A));
        assert_eq!(ranges("Cs"), [(0xD800, 0xDFFF)]);
        assert_eq!(ranges("Any"), [(0, MAX_RUNE)]);
        assert_eq!(ranges("Cn").last(), Some(&(0x10FFFE, 0x10FFFF)));
        assert_eq!(ranges("Sidetic")[0], (0x10940, 0x10959));
        assert!(!unicode_class("Lc").expect("Lc").1);
        // A script's short name, scripts without characters, and white
        // space.
        for name in [
            "Latn",
            "Unknown",
            "Katakanaorhiragana",
            "Blis",
            "Greek\t",
            "",
        ] {
            assert!(unicode_class(name).is_none(), "{name}");
        }
    }
}

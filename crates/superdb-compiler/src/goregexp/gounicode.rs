//! Go's `unicode` case folding and the tables `regexp/syntax` builds
//! `\p{...}` classes from, from [`tables`], which is generated from the Go
//! toolchain's own tables (Unicode 17.0 for Go 1.27) so that goregexp
//! doesn't depend on regex_syntax's Unicode version.  To regenerate it,
//! see `crates/superdb-compiler/gen/unicode`.
//!
//! The runtime has a copy of this module and of its generator
//! (`superdb-runtime`'s `gounicode`); the two should become one.

// Generated: not every table is used here.
#[allow(dead_code)]
pub mod tables;

use tables::{CASE_RANGES, FOLD_ORBIT, GC_RUNS, SCRIPT_RUNS, Table, UPPER_LOWER};

/// Go's `unicode.UpperCase`.
const UPPER_CASE: usize = 0;
/// Go's `unicode.LowerCase`.
const LOWER_CASE: usize = 1;

/// Go's `unicode.MaxRune`.
pub const MAX_RUNE: u32 = 0x10FFFF;

/// Go's `lookupCaseRange` on `unicode.CaseRanges`.
fn lookup_case_range(r: u32) -> Option<&'static (u32, u32, [i32; 3])> {
    let i = CASE_RANGES.partition_point(|cr| cr.1 < r);
    CASE_RANGES.get(i).filter(|cr| cr.0 <= r)
}

/// Go's `convertCase`.
fn convert_case(case: usize, r: u32, cr: &(u32, u32, [i32; 3])) -> u32 {
    let delta = cr.2[case];
    if delta >= UPPER_LOWER {
        // In an Upper-Lower sequence, which always starts with an upper
        // case letter, the characters at even offsets from the start are
        // upper case and the ones at odd offsets lower case.
        return cr.0 + (((r - cr.0) & !1) | (case as u32 & 1));
    }
    r.wrapping_add_signed(delta)
}

/// Go's `unicode.SimpleFold`: the next code point in `r`'s case-fold
/// orbit (the smallest one greater than `r`, else the smallest).
pub fn simple_fold(r: u32) -> u32 {
    if r > MAX_RUNE {
        return r;
    }
    if let Ok(i) = FOLD_ORBIT.binary_search_by_key(&r, |p| p.0) {
        return FOLD_ORBIT[i].1;
    }
    match lookup_case_range(r) {
        Some(cr) => {
            let l = convert_case(LOWER_CASE, r, cr);
            if l != r {
                return l;
            }
            convert_case(UPPER_CASE, r, cr)
        }
        None => r,
    }
}

/// Calls `f` on each code point in `lo..=hi` whose case-fold orbit isn't
/// just itself, in increasing order.
pub fn for_each_folding(lo: u32, hi: u32, mut f: impl FnMut(u32)) {
    // Such a code point is in a case range or FOLD_ORBIT (where a few
    // fold to themselves).
    let mut f = |r| {
        if simple_fold(r) != r {
            f(r)
        }
    };
    let mut orbit = FOLD_ORBIT[FOLD_ORBIT.partition_point(|p| p.0 < lo)..]
        .iter()
        .map(|p| p.0)
        .take_while(|&r| r <= hi)
        .peekable();
    let start = CASE_RANGES.partition_point(|cr| cr.1 < lo);
    for cr in &CASE_RANGES[start..] {
        if cr.0 > hi {
            break;
        }
        for r in cr.0.max(lo)..=cr.1.min(hi) {
            while let Some(o) = orbit.next_if(|&o| o < r) {
                f(o);
            }
            orbit.next_if_eq(&r);
            f(r);
        }
    }
    orbit.for_each(f);
}

/// The code points of `table` as sorted, disjoint, non-adjacent ranges.
pub fn table_ranges(table: Table) -> Vec<(u32, u32)> {
    let (runs, matches): (&[u32], Box<dyn Fn(u8) -> bool>) = match table {
        Table::Ranges(r) => return r.to_vec(),
        Table::Categories(mask) => (GC_RUNS, Box::new(move |v| mask & (1 << v) != 0)),
        Table::Script(s) => (SCRIPT_RUNS, Box::new(move |v| v == s)),
    };
    let mut out: Vec<(u32, u32)> = Vec::new();
    for (i, &run) in runs.iter().enumerate() {
        if !matches((run & 0xFF) as u8) {
            continue;
        }
        let lo = run >> 8;
        let hi = runs.get(i + 1).map_or(MAX_RUNE, |next| (next >> 8) - 1);
        match out.last_mut() {
            Some(last) if last.1 + 1 == lo => last.1 = hi,
            _ => out.push((lo, hi)),
        }
    }
    out
}

/// What Go's `regexp/syntax` `unicodeTable` returns for the canonical
/// name `name`: the table, whether it has a fold table (whose code points
/// are the table's case-fold orbits), and whether to negate.
pub fn unicode_class(name: &str) -> Option<(Table, bool, bool)> {
    let classes = tables::UNICODE_CLASSES;
    let i = classes.binary_search_by(|c| c.0.cmp(name)).ok()?;
    let (_, table, fold, negate) = classes[i];
    Some((table, fold, negate))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(orbit(0x1E9E), [0x1E9E, 0xDF]);
        assert_eq!(orbit(0xA7CB), [0xA7CB, 0x264]);
        // New in Unicode 17.
        assert_eq!(orbit(0xA7D3), [0xA7D3, 0xA7D2]);
        assert_eq!(orbit('1' as u32), ['1' as u32]);
        assert_eq!(simple_fold(MAX_RUNE + 1), MAX_RUNE + 1);
        // for_each_folding finds exactly the code points that fold, which
        // are all within Go's regexp/syntax minFold..=maxFold.
        let mut found = Vec::new();
        for_each_folding(0, MAX_RUNE, |r| found.push(r));
        let want: Vec<u32> = (0..=MAX_RUNE).filter(|&r| simple_fold(r) != r).collect();
        assert_eq!(found, want);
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
    fn tables() {
        assert_eq!(tables::VERSION, "17.0.0");
        assert!(tables::UNICODE_CLASSES.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(GC_RUNS.windows(2).all(|w| w[0] >> 8 < w[1] >> 8));
        assert!(SCRIPT_RUNS.windows(2).all(|w| w[0] >> 8 < w[1] >> 8));
        assert_eq!(GC_RUNS[0] >> 8, 0);
        assert_eq!(SCRIPT_RUNS[0] >> 8, 0);
        let (latin, ..) = unicode_class("Latin").expect("Latin");
        assert_eq!(table_ranges(latin)[0], (0x41, 0x5A));
        assert!(unicode_class("latin").is_none());
        let (cn, fold, negate) = unicode_class("Assigned").expect("Assigned");
        assert!(fold && negate);
        assert_eq!(table_ranges(cn).last(), Some(&(0x10FFFE, 0x10FFFF)));
        // Go has no FoldCategory["LC"].
        let (_, fold, _) = unicode_class("Lc").expect("Lc");
        assert!(!fold);
        let (sidetic, ..) = unicode_class("Sidetic").expect("Sidetic");
        assert!(!table_ranges(sidetic).is_empty());
        let (cs, ..) = unicode_class("Cs").expect("Cs");
        assert_eq!(table_ranges(cs), [(0xD800, 0xDFFF)]);
    }
}

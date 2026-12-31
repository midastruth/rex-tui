//! How many columns Rex gives a character, and which characters it joins into
//! one cluster (mode 2027). Checked against Rex 1.0.1 for every character.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Characters (first, last, columns) for which Rex and `unicode-width` differ.
#[rustfmt::skip]
const EXCEPTIONS: [(char, char, usize); 72] = [
    ('\u{ad}', '\u{ad}', 1),
    ('\u{605}', '\u{605}', 1),
    ('\u{70f}', '\u{70f}', 1),
    ('\u{890}', '\u{891}', 1),
    ('\u{8e2}', '\u{8e2}', 1),
    ('\u{9be}', '\u{9be}', 1),
    ('\u{9d7}', '\u{9d7}', 1),
    ('\u{b3e}', '\u{b3e}', 1),
    ('\u{b57}', '\u{b57}', 1),
    ('\u{bbe}', '\u{bbe}', 1),
    ('\u{bd7}', '\u{bd7}', 1),
    ('\u{cc0}', '\u{cc0}', 1),
    ('\u{cc2}', '\u{cc2}', 1),
    ('\u{cc7}', '\u{cc8}', 1),
    ('\u{cca}', '\u{ccb}', 1),
    ('\u{cd5}', '\u{cd6}', 1),
    ('\u{d3e}', '\u{d3e}', 1),
    ('\u{d4e}', '\u{d4e}', 1),
    ('\u{d57}', '\u{d57}', 1),
    ('\u{dcf}', '\u{dcf}', 1),
    ('\u{ddf}', '\u{ddf}', 1),
    ('\u{115f}', '\u{115f}', 0),
    ('\u{1715}', '\u{1715}', 1),
    ('\u{1734}', '\u{1734}', 1),
    ('\u{17a4}', '\u{17a4}', 1),
    ('\u{17d8}', '\u{17d8}', 1),
    ('\u{1b35}', '\u{1b35}', 1),
    ('\u{1b3b}', '\u{1b3b}', 1),
    ('\u{1b3d}', '\u{1b3d}', 1),
    ('\u{1b43}', '\u{1b44}', 1),
    ('\u{1baa}', '\u{1baa}', 1),
    ('\u{1bf2}', '\u{1bf3}', 1),
    ('\u{2028}', '\u{2029}', 0),
    ('\u{2d7f}', '\u{2d7f}', 0),
    ('\u{2e3a}', '\u{2e3b}', 2),
    ('\u{302e}', '\u{302f}', 2),
    ('\u{a8fa}', '\u{a8fa}', 1),
    ('\u{a953}', '\u{a953}', 1),
    ('\u{a9c0}', '\u{a9c0}', 1),
    ('\u{111c0}', '\u{111c0}', 1),
    ('\u{111c2}', '\u{111c3}', 1),
    ('\u{11235}', '\u{11235}', 1),
    ('\u{1133e}', '\u{1133e}', 1),
    ('\u{1134d}', '\u{1134d}', 1),
    ('\u{11357}', '\u{11357}', 1),
    ('\u{113b8}', '\u{113b8}', 1),
    ('\u{113c2}', '\u{113c2}', 1),
    ('\u{113c5}', '\u{113c5}', 1),
    ('\u{113c7}', '\u{113c9}', 1),
    ('\u{113cf}', '\u{113cf}', 1),
    ('\u{113d1}', '\u{113d1}', 1),
    ('\u{114b0}', '\u{114b0}', 1),
    ('\u{114bd}', '\u{114bd}', 1),
    ('\u{115af}', '\u{115af}', 1),
    ('\u{116b6}', '\u{116b6}', 1),
    ('\u{11930}', '\u{11930}', 1),
    ('\u{1193d}', '\u{1193d}', 1),
    ('\u{1193f}', '\u{1193f}', 1),
    ('\u{11941}', '\u{11941}', 1),
    ('\u{11a84}', '\u{11a89}', 1),
    ('\u{11d46}', '\u{11d46}', 1),
    ('\u{11f02}', '\u{11f02}', 1),
    ('\u{11f41}', '\u{11f41}', 1),
    ('\u{16d63}', '\u{16d63}', 0),
    ('\u{16d67}', '\u{16d6a}', 0),
    ('\u{16ff0}', '\u{16ff1}', 2),
    ('\u{1d165}', '\u{1d166}', 1),
    ('\u{1d16d}', '\u{1d172}', 1),
    ('\u{1d250}', '\u{1d252}', 1),
    ('\u{1d25f}', '\u{1d25f}', 1),
    ('\u{1d280}', '\u{1d281}', 1),
    ('\u{1f1e6}', '\u{1f1ff}', 2),
];

/// The columns of a character on its own; none for control characters.
pub fn width(c: char) -> Option<usize> {
    if c.is_ascii() {
        return c.width();
    }
    let after = EXCEPTIONS.partition_point(|(first, ..)| *first <= c);
    match after.checked_sub(1).map(|index| EXCEPTIONS[index]) {
        Some((_, last, width)) if c <= last => Some(width),
        _ => c.width(),
    }
}

/// What a character does to the cluster before it.
#[derive(Debug, PartialEq)]
pub enum Join {
    /// It starts a cluster of its own.
    No,
    /// It belongs to the cluster, but the cluster does not take it.
    Dropped,
    Same,
    Wide,
    Narrow,
}

/// Whether `c` belongs to the cluster that is `first` and then `rest`.
pub fn join(first: char, rest: &[char], c: char) -> Join {
    // Rex never joins these; CJK is only left out early because it is common.
    if u32::from(c) <= 0xff || matches!(c, '\u{3400}'..='\u{9fff}') {
        return Join::No;
    }
    let last = *rest.last().unwrap_or(&first);
    let pair_width = || [last, c].iter().collect::<String>().width();
    if matches!(c, '\u{1f3fb}'..='\u{1f3ff}') {
        // Only some emoji take a skin tone.
        let takes = width(last).is_some_and(|width| width > 0) && pair_width() == 2;
        return if takes { Join::Wide } else { Join::No };
    }
    let cluster: String = [first].iter().chain(rest).chain([&c]).collect();
    if cluster.graphemes(true).nth(1).is_some() {
        return Join::No;
    }
    let last_width = width(last);
    match c {
        '\u{fe0e}' | '\u{fe0f}' => {
            // Whether `last` has both a text and an emoji form.
            let has_forms = match last_width {
                _ if matches!(last, '\u{1f1e6}'..='\u{1f1ff}') => false,
                Some(1) => [last, '\u{fe0f}'].iter().collect::<String>().width() == 2,
                Some(2) => [last, '\u{fe0e}'].iter().collect::<String>().width() == 1,
                _ => false,
            };
            match c {
                _ if !has_forms => Join::Dropped,
                '\u{fe0f}' => Join::Wide,
                _ => Join::Narrow,
            }
        }
        _ if width(c) == Some(0) => Join::Same,
        _ => Join::Wide,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_follow_rex() {
        for (c, columns) in [('a', 1), ('中', 2), ('\u{301}', 0), ('\u{1f1eb}', 2)] {
            assert_eq!(width(c), Some(columns), "{c:?}");
        }
        assert!(EXCEPTIONS.is_sorted());
    }

    #[test]
    fn joins_like_rex() {
        for (cluster, next, expected) in [
            ("⚠", '\u{fe0f}', Join::Wide),
            ("⌚", '\u{fe0e}', Join::Narrow),
            ("a", '\u{fe0f}', Join::Dropped),
            ("👨", '\u{200d}', Join::Same),
            ("👨\u{200d}", '💻', Join::Wide),
            ("👨", '💻', Join::No),
            ("👨", '\u{1f3fb}', Join::Wide),
            ("🚀", '\u{1f3fb}', Join::No),
            ("🇫", '🇷', Join::Wide),
            ("🇫🇷", '🇩', Join::No),
            ("न", '\u{93f}', Join::Wide),
        ] {
            let mut chars = cluster.chars();
            let first = chars.next().unwrap();
            let rest: Vec<char> = chars.collect();
            assert_eq!(join(first, &rest, next), expected, "{cluster:?} {next:?}");
        }
    }
}

use aho_corasick::packed;
use regex::bytes::Regex;
use regex_syntax::hir::{Hir, HirKind, Look, literal::Extractor};

use super::single_byte_class;

#[derive(Debug)]
enum SuffixClass {
    Alphanumeric,
    UpperOrDigit,
    Other,
}

impl SuffixClass {
    fn classify(table: &[bool; 256]) -> Self {
        let exact =
            |accept: fn(u8) -> bool| (0..=u8::MAX).all(|b| table[usize::from(b)] == accept(b));
        if exact(|b| b.is_ascii_alphanumeric()) {
            Self::Alphanumeric
        } else if exact(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) {
            Self::UpperOrDigit
        } else {
            Self::Other
        }
    }
}

/// The finite form `\b<exact ASCII word prefix><word class>{min,max}\b`.
/// Ambiguous byte boundaries continue through the original regex.
#[derive(Debug)]
pub(super) struct FiniteToken {
    prefixes: packed::Searcher,
    suffix: [bool; 256],
    class: SuffixClass,
    minimum: usize,
    maximum: usize,
}

impl FiniteToken {
    pub fn from_hir(hir: &Hir) -> Option<Self> {
        let HirKind::Concat(parts) = hir.kind() else {
            return None;
        };
        let [first, prefix @ .., tail, last] = parts.as_slice() else {
            return None;
        };
        if !matches!(first.kind(), HirKind::Look(Look::WordUnicode))
            || !matches!(last.kind(), HirKind::Look(Look::WordUnicode))
        {
            return None;
        }
        let HirKind::Repetition(repetition) = tail.kind() else {
            return None;
        };
        let maximum = repetition.max? as usize;
        let minimum = repetition.min as usize;
        if !repetition.greedy || minimum == 0 {
            return None;
        }
        let suffix = single_byte_class(&repetition.sub)?;
        if (0..=u8::MAX).any(|byte| suffix[usize::from(byte)] && !ascii_word(byte)) {
            return None;
        }
        let prefix = Hir::concat(prefix.to_vec());
        let width = prefix.properties().maximum_len()?;
        if !(3..=32).contains(&width)
            || prefix.properties().minimum_len()? != width
            || !prefix.properties().look_set().is_empty()
        {
            return None;
        }
        let literals = Extractor::new()
            .limit_class(16)
            .limit_total(16)
            .limit_literal_len(width)
            .extract(&prefix);
        let literals = literals.literals()?;
        if literals.is_empty()
            || literals.iter().any(|literal| {
                !literal.is_exact()
                    || literal.as_bytes().len() != width
                    || !literal.as_bytes().iter().copied().all(ascii_word)
            })
        {
            return None;
        }
        let prefixes = packed::Config::new()
            .heuristic_pattern_limits(false)
            .builder()
            .extend(literals.iter().map(|literal| literal.as_bytes()))
            .build()?;
        Some(Self {
            prefixes,
            class: SuffixClass::classify(&suffix),
            suffix,
            minimum,
            maximum,
        })
    }

    // Non-short-circuit reductions allow vectorization for the two exact
    // ASCII classes. Resume at the start of a mixed group for the exact end.
    fn suffix_len(&self, tail: &[u8]) -> usize {
        let mut length = 0;
        while let Some(group) = tail[length..].first_chunk::<16>() {
            let valid = match self.class {
                SuffixClass::Alphanumeric => group
                    .iter()
                    .fold(true, |ok, byte| ok & byte.is_ascii_alphanumeric()),
                SuffixClass::UpperOrDigit => group.iter().fold(true, |ok, byte| {
                    ok & (byte.is_ascii_digit() | byte.is_ascii_uppercase())
                }),
                SuffixClass::Other => break,
            };
            if !valid {
                break;
            }
            length += group.len();
        }
        length
            + tail[length..]
                .iter()
                .take_while(|&&byte| self.suffix[usize::from(byte)])
                .count()
    }

    pub fn find(
        &self,
        bytes: &[u8],
        mut from: usize,
        before: usize,
        regex: &Regex,
    ) -> Option<(usize, usize)> {
        let fallback = loop {
            if from >= before {
                return None;
            }
            let marker = self.prefixes.find_in(bytes, (from..bytes.len()).into())?;
            let start = marker.start();
            if start >= before {
                return None;
            }
            from = start + 1;
            if let Some(&left) = bytes[..start].last() {
                if !left.is_ascii() {
                    break start;
                }
                if ascii_word(left) {
                    continue;
                }
            }
            let tail = &bytes[marker.end()..];
            let length = self.suffix_len(&tail[..tail.len().min(self.maximum)]);
            if length < self.minimum {
                continue;
            }
            let end = marker.end() + length;
            match bytes.get(end) {
                Some(right) if !right.is_ascii() => break start,
                // Each earlier endpoint has word bytes on both sides.
                Some(&right) if ascii_word(right) => {}
                _ => return Some((start, end)),
            }
        };
        regex
            .find_at(bytes, fallback)
            .filter(|hit| hit.start() < before)
            .map(|hit| (hit.start(), hit.end()))
    }
}

fn ascii_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_suffix_matches_the_table_at_every_lane_and_tail() {
        if packed::Searcher::new(["PREF_"]).is_none() {
            return;
        }
        for class in ["A-Za-z0-9", "A-Z0-9", "A-Z0-9_"] {
            let pattern = format!(r"\bPREF_[{class}]{{1,64}}\b");
            let hir = regex_syntax::Parser::new().parse(&pattern).unwrap();
            let token = FiniteToken::from_hir(&hir).unwrap();
            for position in 0..37 {
                for value in 0..=u8::MAX {
                    let mut tail = [b'A'; 37];
                    tail[position] = value;
                    let expected = if token.suffix[usize::from(value)] {
                        tail.len()
                    } else {
                        position
                    };
                    assert_eq!(
                        token.suffix_len(&tail),
                        expected,
                        "{class}: {value} at {position}"
                    );
                }
            }
        }
    }

    #[test]
    fn finite_token_preserves_regex_spans_and_word_boundaries() {
        let pattern = r"\b(?:PREF|PREX)_[A-Z0-9]{2,5}\b";
        let hir = regex_syntax::ParserBuilder::new()
            .utf8(false)
            .build()
            .parse(pattern)
            .unwrap();
        if packed::Searcher::new(["PREF_"]).is_none() {
            return;
        }
        let token = FiniteToken::from_hir(&hir).expect("finite token proof");
        let regex = Regex::new(pattern).unwrap();
        let edges: &[&[u8]] = &[
            b"",
            b"!",
            b"z",
            b"_",
            b"\xff",
            "é".as_bytes(),
            "。".as_bytes(),
        ];
        for &left in edges {
            for &right in edges {
                for tail in [b"A".as_slice(), b"AB", b"AB123", b"AB1234"] {
                    let bytes = [left, b"PREF_", tail, right, b" PREX_XY"].concat();
                    for from in 0..=bytes.len() {
                        for before in from..=bytes.len() {
                            let expected = regex
                                .find_at(&bytes, from)
                                .filter(|hit| hit.start() < before)
                                .map(|hit| (hit.start(), hit.end()));
                            assert_eq!(
                                token.find(&bytes, from, before, &regex),
                                expected,
                                "{bytes:?} from {from}, before {before}"
                            );
                        }
                    }
                }
            }
        }
    }
}

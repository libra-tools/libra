//! Shared necessary-marker indices for unchanged source frames.
//! Negative certificates survive edits only with the independent placeholder
//! and bounded-prefix proof recorded by `mutation_unsafe`.

use std::{collections::BTreeMap, io};

use aho_corasick::{AhoCorasick, AhoCorasickKind};
use regex_syntax::hir::{Class, Hir, HirKind, literal::Extractor};

use super::{
    super::cannot_consume_placeholder_delimiters, MAX_RULES, MAX_WIDTH, Rule, class_width, invalid,
    one_class, rule_has_effect,
};

const MAX_LITERAL_BYTES: usize = 4096;
const MAX_INDEX_BYTES: usize = 1024 * 1024;
const MAX_MARKER_BYTES: usize = 32;
const MAX_PAIR_PROBES: usize = 8;

#[derive(Debug)]
pub(super) struct Index {
    scanner: Scanner,
    owners: Vec<u64>,
    literals: Vec<Vec<u8>>,
    refiners: Vec<Option<Refiner>>,
    pub always: u64,
    pub lookahead: usize,
    pub mutation_unsafe: u64,
}

#[derive(Debug)]
enum Scanner {
    Pairs(PairIndex),
    Dfa(AhoCorasick),
    Empty,
}

impl Scanner {
    fn fallback(literals: &[Vec<u8>]) -> io::Result<Self> {
        if literals.is_empty() {
            return Ok(Self::Empty);
        }
        AhoCorasick::builder()
            .kind(Some(AhoCorasickKind::DFA))
            .ascii_case_insensitive(true)
            .build(literals)
            .map(Self::Dfa)
            .map_err(|_| invalid("cannot build candidate-index DFA"))
    }

    fn memory_usage(&self) -> usize {
        match self {
            Self::Pairs(pairs) => {
                pairs.heads.capacity() * size_of::<u16>()
                    + pairs.probes.capacity() * size_of::<Probe>()
            }
            Self::Dfa(matcher) => matcher.memory_usage(),
            Self::Empty => 0,
        }
    }
}

/// Each marker contributes one necessary adjacent byte pair. A zero head
/// rules out this position. Nonzero heads address short, one-based chains.
/// Scanning every position includes overlaps without rescanning the frame.
#[derive(Debug)]
struct PairIndex {
    heads: Vec<u16>,
    probes: Vec<Probe>,
}

#[derive(Debug)]
struct Probe {
    next: u16,
    pattern: u16,
    // Offset of the pair in the literal. A separator pairs with its predecessor.
    offset: Option<u8>,
}

fn key(left: u8, right: u8) -> usize {
    usize::from(u16::from_le_bytes([left, right]))
}

fn cases(byte: u8) -> impl Iterator<Item = u8> {
    std::iter::once(byte).chain(
        byte.is_ascii_lowercase()
            .then_some(byte.to_ascii_uppercase()),
    )
}

impl PairIndex {
    fn build(
        literals: &[Vec<u8>],
        owners: &[u64],
        separator_start: usize,
        refiners: &[Option<Refiner>],
    ) -> Option<Self> {
        if literals.is_empty()
            || literals[..separator_start]
                .iter()
                .any(|literal| literal.len() < 2)
        {
            return None;
        }
        let mut index = Self {
            heads: vec![0; 1 << 16],
            probes: Vec::new(),
        };
        for (pattern, separator) in literals.iter().enumerate().skip(separator_start) {
            for previous in 0..=u8::MAX {
                // A non-ASCII byte might end a Unicode codepoint or match a
                // binary class. Only the original refiner can decide that.
                if !previous.is_ascii()
                    || refiners.iter().enumerate().any(|(i, r)| {
                        owners[pattern] & (1 << i) != 0
                            && r.as_ref().is_none_or(|r| r.ascii[usize::from(previous)])
                    })
                {
                    for right in cases(separator[0]) {
                        index.insert(key(previous, right), pattern, None)?;
                    }
                }
            }
        }
        for (pattern, literal) in literals[..separator_start].iter().enumerate() {
            // Prefer an unused pair near the end to separate shared prefixes.
            let (offset, pair) = literal
                .windows(2)
                .enumerate()
                .rev()
                .min_by_key(|(_, pair)| {
                    (
                        index.heads[key(pair[0], pair[1])] != 0,
                        pair.iter().all(u8::is_ascii_alphabetic),
                    )
                })?;
            for left in cases(pair[0]) {
                for right in cases(pair[1]) {
                    index.insert(key(left, right), pattern, Some(u8::try_from(offset).ok()?))?;
                }
            }
        }
        Some(index)
    }

    fn insert(&mut self, slot: usize, pattern: usize, offset: Option<u8>) -> Option<()> {
        let mut cursor = self.heads[slot];
        for _ in 1..MAX_PAIR_PROBES {
            if cursor == 0 {
                break;
            }
            cursor = self.probes[usize::from(cursor) - 1].next;
        }
        if cursor != 0 {
            return None;
        }
        self.probes.push(Probe {
            next: self.heads[slot],
            pattern: u16::try_from(pattern).ok()?,
            offset,
        });
        self.heads[slot] = u16::try_from(self.probes.len()).ok()?;
        Some(())
    }
}

#[derive(Debug)]
struct Refiner {
    class: Class,
    ascii: [bool; 128],
    minimum: u32,
    marker_length: usize,
}

impl Refiner {
    fn new((class, minimum): (Class, u32), marker_length: usize) -> Self {
        let mut ascii = [false; 128];
        for (byte, accepted) in ascii.iter_mut().enumerate() {
            *accepted = class_width(&class, &[byte as u8]).is_some();
        }
        Self {
            class,
            ascii,
            minimum,
            marker_length,
        }
    }

    fn possible(&self, bytes: &[u8], mut end: usize) -> bool {
        for _ in 0..self.minimum {
            let Some(&last) = bytes.get(..end).and_then(|bytes| bytes.last()) else {
                return false;
            };
            if last.is_ascii() {
                if !self.ascii[usize::from(last)] {
                    return false;
                }
                end -= 1;
            } else {
                let Some(width) = (1..=4).find(|&width| {
                    end >= width
                        && class_width(&self.class, &bytes[end - width..end]) == Some(width)
                }) else {
                    return false;
                };
                end -= width;
            }
        }
        true
    }
}

fn literal_prefixes(hir: &Hir, length: usize) -> Option<Vec<Vec<u8>>> {
    let mut extractor = Extractor::new();
    extractor
        .limit_class(16)
        .limit_total(64)
        .limit_repeat(4)
        .limit_literal_len(length);
    let sequence = extractor.extract(hir);
    let literals = sequence.literals()?;
    if literals.is_empty() || literals.iter().any(|literal| literal.as_bytes().is_empty()) {
        return None;
    }
    Some(
        literals
            .iter()
            .map(|literal| literal.as_bytes().to_vec())
            .collect(),
    )
}

fn compact_prefixes(markers: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut groups = BTreeMap::<Vec<u8>, Vec<u8>>::new();
    for marker in markers {
        let key = marker[..marker.len().min(3)].to_vec();
        groups
            .entry(key)
            .and_modify(|prefix| {
                let common = prefix
                    .iter()
                    .zip(&marker)
                    .take_while(|(left, right)| left == right)
                    .count();
                prefix.truncate(common);
            })
            .or_insert(marker);
    }
    groups.into_values().collect()
}

struct Marker {
    literals: Vec<Vec<u8>>,
    distance: usize,
    previous: Option<(Class, u32)>,
    prefix_bounded: bool,
}

fn marker(hir: &Hir) -> Option<Marker> {
    let prefixes = literal_prefixes(hir, MAX_MARKER_BYTES).or_else(|| literal_prefixes(hir, 3));
    // Formats such as Telegram and Discord have a bounded numeric/Unicode
    // prefix before ':' / '.'. A necessary internal marker is substantially
    // more selective than enumerating Unicode leading bytes.
    if prefixes
        .as_ref()
        .is_none_or(|items| items.iter().all(|item| item.len() < 3))
        && let HirKind::Concat(parts) = hir.kind()
    {
        let mut distance = 0usize;
        for (index, part) in parts.iter().enumerate() {
            if let HirKind::Literal(literal) = part.kind()
                && !literal.0.is_empty()
                && distance <= MAX_WIDTH
            {
                let previous = index
                    .checked_sub(1)
                    .and_then(|index| match parts[index].kind() {
                        HirKind::Repetition(rep) if rep.min > 0 => {
                            one_class(&rep.sub).map(|class| (class, rep.min))
                        }
                        HirKind::Class(class) => Some((class.clone(), 1)),
                        _ => None,
                    });
                return Some(Marker {
                    literals: vec![literal.0[..literal.0.len().min(MAX_MARKER_BYTES)].to_vec()],
                    distance,
                    previous,
                    prefix_bounded: cannot_consume_placeholder_delimiters(&Hir::concat(
                        parts[..=index].to_vec(),
                    )),
                });
            }
            distance = distance.checked_add(part.properties().maximum_len()?)?;
        }
    }
    prefixes.map(|literals| Marker {
        literals,
        distance: 0,
        previous: None,
        prefix_bounded: true,
    })
}

impl Index {
    pub fn build(patterns: &[(&'static str, &str)], rules: &[Rule]) -> io::Result<Self> {
        if patterns.len() > MAX_RULES {
            return Err(invalid("too many candidate-index rules"));
        }
        let mut literals = BTreeMap::<Vec<u8>, u64>::new();
        let mut separators = BTreeMap::<Vec<u8>, u64>::new();
        let mut always = 0u64;
        let mut mutation_unsafe = 0u64;
        let mut lookahead = 0;
        let mut bytes = 0;
        let mut refiners = (0..patterns.len()).map(|_| None).collect::<Vec<_>>();
        for (index, &(_, pattern)) in patterns.iter().enumerate() {
            let bit = 1u64 << index;
            let hir = regex_syntax::ParserBuilder::new()
                .utf8(false)
                .build()
                .parse(pattern)
                .map_err(|_| invalid("cannot parse candidate-index rule"))?;
            let Some(Marker {
                literals: mut markers,
                distance,
                previous,
                prefix_bounded,
            }) = marker(&hir)
            else {
                always |= bit;
                mutation_unsafe |= bit;
                continue;
            };
            let marker_length = markers.first().map_or(0, Vec::len);
            // Case folding here is an over-approximation even for sensitive
            // rules. Their original validators still decide actual matches.
            for marker in &mut markers {
                marker.make_ascii_lowercase();
            }
            // Finite hex/digit classes may enumerate many continuations of
            // an already-selective literal. Their shared prefix is necessary
            // too; retain at least three bytes before merging alternatives.
            markers = compact_prefixes(markers);
            let additional = markers
                .iter()
                .filter(|literal| !literals.contains_key(*literal))
                .map(Vec::len)
                .sum::<usize>();
            if bytes + additional > MAX_LITERAL_BYTES {
                always |= bit;
                mutation_unsafe |= bit;
                continue;
            }
            let rule = &rules[index];
            let head = rule.token.as_ref().map_or(&rule.regex, |token| &token.head);
            let head_bounded = regex_syntax::ParserBuilder::new()
                .utf8(false)
                .build()
                .parse(head.as_str())
                .is_ok_and(|head| cannot_consume_placeholder_delimiters(&head));
            let full_bounded = cannot_consume_placeholder_delimiters(&hir);
            let mut unsafe_edit = distance > 0 && !prefix_bounded
                || markers
                    .iter()
                    .any(|marker| marker.contains(&b'<') || marker.contains(&b'>'));
            for replacement in rules {
                if unsafe_edit {
                    break;
                }
                let placeholder = format!("<REDACTED:{}>", replacement.id);
                if markers.iter().any(|marker| {
                    placeholder
                        .to_ascii_lowercase()
                        .as_bytes()
                        .windows(marker.len())
                        .any(|bytes| bytes == marker)
                }) {
                    unsafe_edit = !head_bounded
                        || head.is_match(placeholder.as_bytes())
                            && (!full_bounded || rule_has_effect(rule, placeholder.as_bytes()));
                }
            }
            if unsafe_edit {
                mutation_unsafe |= bit;
            }
            bytes += additional;
            let separator = marker_length == 1 && previous.is_some();
            refiners[index] = previous.map(|previous| Refiner::new(previous, marker_length));
            for literal in markers {
                lookahead = lookahead.max(distance + literal.len() - 1);
                if separator {
                    *separators.entry(literal).or_default() |= bit;
                } else {
                    *literals.entry(literal).or_default() |= bit;
                }
            }
        }
        // A short standalone marker has no required neighbor. Fall back to
        // overlapping DFA search for it, or if any pair chain is too long.
        let separator_start = literals.len();
        let (literals, owners): (Vec<_>, Vec<_>) = literals.into_iter().chain(separators).unzip();
        let scanner = match PairIndex::build(&literals, &owners, separator_start, &refiners) {
            Some(pairs) => Scanner::Pairs(pairs),
            None => Scanner::fallback(&literals)?,
        };
        if scanner.memory_usage() > MAX_INDEX_BYTES {
            return Ok(Self {
                scanner: Scanner::Empty,
                owners: Vec::new(),
                literals: Vec::new(),
                refiners,
                always: (1u64 << patterns.len()) - 1,
                lookahead: 0,
                mutation_unsafe: (1u64 << patterns.len()) - 1,
            });
        }
        Ok(Self {
            scanner,
            owners,
            literals,
            refiners,
            always,
            lookahead,
            mutation_unsafe,
        })
    }

    pub fn candidates(&self, bytes: &[u8]) -> u64 {
        let mut mask = self.always;
        if let Scanner::Pairs(pairs) = &self.scanner {
            // Nine bytes cover eight adjacent pairs. Advance by eight so
            // the last byte starts the next group, including the scalar tail.
            let mut position = 0;
            while let Some(chunk) = bytes[position..].first_chunk::<9>() {
                let heads: [u16; 8] =
                    std::array::from_fn(|i| pairs.heads[key(chunk[i], chunk[i + 1])]);
                if heads != [0; 8] {
                    for (i, cursor) in heads.into_iter().enumerate() {
                        if cursor != 0 {
                            self.check_pair(pairs, bytes, position + i, cursor, &mut mask);
                        }
                    }
                }
                position += 8;
            }
            for (i, pair) in bytes[position..].windows(2).enumerate() {
                self.check_pair(
                    pairs,
                    bytes,
                    position + i,
                    pairs.heads[key(pair[0], pair[1])],
                    &mut mask,
                );
            }
            return mask;
        }
        if let Scanner::Dfa(matcher) = &self.scanner {
            for hit in matcher.find_overlapping_iter(bytes) {
                self.record(
                    bytes,
                    self.owners[hit.pattern().as_usize()],
                    hit.end(),
                    &mut mask,
                );
            }
        }
        mask
    }

    fn check_pair(
        &self,
        pairs: &PairIndex,
        bytes: &[u8],
        position: usize,
        mut cursor: u16,
        mask: &mut u64,
    ) {
        while cursor != 0 {
            let probe = &pairs.probes[usize::from(cursor) - 1];
            cursor = probe.next;
            let pattern = usize::from(probe.pattern);
            let owners = self.owners[pattern];
            if owners & !*mask == 0 {
                continue;
            }
            let Some(offset) = probe.offset else {
                self.record(bytes, owners, position + 2, mask);
                continue;
            };
            let Some(start) = position.checked_sub(usize::from(offset)) else {
                continue;
            };
            let literal = &self.literals[pattern];
            let end = start + literal.len();
            if bytes
                .get(start..end)
                .is_some_and(|part| part.eq_ignore_ascii_case(literal))
            {
                self.record(bytes, owners, end, mask);
            }
        }
    }

    fn record(&self, bytes: &[u8], owners: u64, end: usize, mask: &mut u64) {
        let mut owners = owners & !*mask;
        while owners != 0 {
            let index = owners.trailing_zeros() as usize;
            let bit = 1u64 << index;
            if self.refiners[index]
                .as_ref()
                .is_none_or(|refiner| refiner.possible(bytes, end - refiner.marker_length))
            {
                *mask |= bit;
            }
            owners &= !bit;
        }
    }

    #[cfg(test)]
    pub fn memory_usage(&self) -> usize {
        self.scanner.memory_usage()
    }
}

#[cfg(test)]
mod tests {
    use super::{super::StreamingRedactor, Scanner};

    fn force_dfa(engine: &mut StreamingRedactor) {
        let index = std::sync::Arc::get_mut(&mut engine.index).unwrap();
        index.scanner = Scanner::fallback(&index.literals).unwrap();
    }

    #[test]
    fn pair_scan_keeps_every_overlapping_literals_rule_bit() {
        let patterns = [
            ("a", "AB"),
            ("b", "ABC"),
            ("c", "BCDE"),
            ("d", "ABA"),
            ("e", "XAB"),
            ("f", "BAB"),
            ("g", "BA"),
        ];
        let engine = StreamingRedactor::with_patterns(&patterns).unwrap();
        let mut fallback = StreamingRedactor::with_patterns(&patterns).unwrap();
        assert!(matches!(engine.index.scanner, Scanner::Pairs(_)));
        force_dfa(&mut fallback);
        let mut state = 0x41ed_0123_u64;
        for _ in 0..2000 {
            let input = (0..96)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    b"ABCDE X"[(state as usize) % 7]
                })
                .collect::<Vec<_>>();
            let mask = engine.index.candidates(&input);
            assert_eq!(mask, fallback.index.candidates(&input));
            for (index, rule) in engine.rules.iter().enumerate() {
                if rule.regex.is_match(&input) {
                    assert_ne!(mask & (1u64 << index), 0, "{input:?}: {}", rule.id);
                }
            }
        }
    }

    #[test]
    fn every_default_marker_and_tail_alignment_agrees_with_overlapping_dfa() {
        let engine = StreamingRedactor::new_default().unwrap();
        // The comparison mutates its scanner, so give it a private index.
        let mut fallback =
            StreamingRedactor::with_patterns(super::super::super::DEFAULT_RULE_PATTERNS).unwrap();
        assert!(matches!(engine.index.scanner, Scanner::Pairs(_)));
        force_dfa(&mut fallback);
        for marker in &engine.index.literals {
            for pad in 0..16 {
                let mut input = vec![b'!'; pad];
                input.extend_from_slice(b"123456789012345678901234");
                input.extend_from_slice(&marker.to_ascii_uppercase());
                for trim in 0..=1 {
                    let bytes = &input[..input.len() - trim];
                    assert_eq!(
                        engine.index.candidates(bytes),
                        fallback.index.candidates(bytes),
                        "marker {marker:?}, padding {pad}, trim {trim}"
                    );
                }
            }
        }
    }

    #[test]
    fn unpaired_markers_and_full_chains_fall_back_without_losing_owners() {
        let single = StreamingRedactor::with_patterns(&[("one", "A"), ("two", "AB")]).unwrap();
        assert!(matches!(single.index.scanner, Scanner::Dfa(_)));
        assert_eq!(single.index.candidates(b"a"), 1);
        assert_eq!(single.index.candidates(b"Ab"), 3);
        let repeated = [
            "aa",
            "aaa",
            "aaaa",
            "aaaaa",
            "aaaaaa",
            "aaaaaaa",
            "aaaaaaaa",
            "aaaaaaaaa",
            "aaaaaaaaaa",
        ];
        let patterns = repeated.map(|literal| (literal, literal));
        let engine = StreamingRedactor::with_patterns(&patterns).unwrap();
        assert!(matches!(engine.index.scanner, Scanner::Dfa(_)));
        assert_eq!(
            engine.index.candidates(b"aAaAaAaAaA"),
            (1 << patterns.len()) - 1
        );
    }

    #[test]
    fn separator_and_literal_can_share_a_pair_with_case_sensitive_predecessors() {
        let patterns = [
            ("literal", "A:"),
            ("upper", r"[A-Z]{2}:"),
            ("lower", r"[a-z]{2}:"),
        ];
        let engine = StreamingRedactor::with_patterns(&patterns).unwrap();
        assert!(matches!(engine.index.scanner, Scanner::Pairs(_)));
        assert_eq!(engine.index.candidates(b"AA:"), 0b011);
        assert_eq!(engine.index.candidates(b"aa:"), 0b101);
        assert_eq!(engine.index.candidates(b"aA:"), 0b001);
        assert_eq!(engine.index.candidates(b":"), 0);
    }

    #[test]
    fn finite_class_expansion_keeps_selective_shared_prefixes() {
        let patterns = [
            ("hex", r"\bCOURSE01_[A-F0-9]{20,40}\b"),
            ("digits", r"\bCOURSE02_[0-9]{16,}\b"),
        ];
        let engine = StreamingRedactor::with_patterns(&patterns).unwrap();
        assert_eq!(engine.index.literals.len(), 2);
        for (input, bit) in [
            (format!("COURSE01_{}", "A".repeat(20)), 1),
            (format!("COURSE01_{}", "F".repeat(40)), 1),
            (format!("COURSE02_{}", "9".repeat(80)), 2),
        ] {
            assert_ne!(engine.index.candidates(input.as_bytes()) & bit, 0);
        }
        assert_eq!(engine.index.candidates(b"ordinary source"), 0);
    }

    #[test]
    fn separator_markers_preserve_ascii_unicode_and_binary_predecessors() {
        let patterns = [
            ("digits", r"\d{2,4}:AB"),
            ("word", r"\w{2}\.[\w-]{2,}"),
            ("binary", r"(?-u:[\x80-\xff]{2}:AB)"),
        ];
        let engine = StreamingRedactor::with_patterns(&patterns).unwrap();
        let full = patterns
            .iter()
            .map(|(_, pattern)| regex::bytes::Regex::new(pattern).unwrap())
            .collect::<Vec<_>>();
        for input in [
            b"12:AB zz.AB".as_slice(),
            "١٢:AB 汉字.AB".as_bytes(),
            "１２:AB 𐐀x.AB".as_bytes(),
            b"\x80\xff:AB",
            b"{\"message\":\"ordinary JSON\"}",
        ] {
            let mask = engine.index.candidates(input);
            for (index, regex) in full.iter().enumerate() {
                if regex.is_match(input) {
                    assert_ne!(
                        mask & (1u64 << index),
                        0,
                        "{input:?}: {}",
                        patterns[index].0
                    );
                }
            }
        }
        assert_eq!(
            engine.index.candidates(b"{\"message\":\"ordinary JSON\"}"),
            0
        );
    }
}

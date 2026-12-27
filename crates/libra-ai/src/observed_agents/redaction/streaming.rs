//! Bounded-window streaming executor.
//!
//! Finite rules and certified terminal byte-class runs are supported. Other
//! unbounded rules need incremental validators and are rejected before I/O.
//! Completion reports apply to the bytes produced by this executor.

mod candidate_index;
mod fence;
mod finite_token;
mod frames;
mod linear;
mod stats;

use std::{
    io::{self, Read, Write},
    sync::{Arc, Mutex, MutexGuard},
};

use regex::bytes::{Regex, RegexBuilder};
use regex_syntax::hir::{Class, ClassUnicode, ClassUnicodeRange, Hir, HirKind};
use stats::Stats;

use super::{MAX_REDACTION_MATCH_SAMPLES, RedactionMatch, RedactionReport};

const BLOCK: usize = 4096;
const CONTEXT: usize = 4;
const MAX_WIDTH: usize = 4096;
const MAX_RULES: usize = 50;
const MAX_ID_BYTES: usize = 128;
const MAX_PATTERN_BYTES: usize = 4096;
const MAX_TOKEN_BYTES: usize = 16 * 1024;
const MAX_WINDOW_BYTES: usize = MAX_TOKEN_BYTES + BLOCK * 2 + CONTEXT * 2;

#[derive(Debug, Clone)]
struct TokenTail {
    head: Regex,
    bytes: [bool; 256],
    steps: Option<Vec<ScanStep>>,
}

struct TokenPlan {
    head: String,
    width: usize,
    bytes: [bool; 256],
    steps: Option<Vec<StepPlan>>,
}

#[derive(Debug, Clone)]
enum ScanStep {
    Class(Class),
    Finite { regex: Regex, width: usize },
}

enum StepPlan {
    Class(Class),
    Finite { pattern: String, width: usize },
}

#[derive(Debug, Clone)]
struct Rule {
    id: &'static str,
    regex: Regex,
    width: usize,
    token: Option<TokenTail>,
    finite_token: Option<Arc<finite_token::FiniteToken>>,
    linear: Option<Arc<linear::Validator>>,
    fence: Option<Arc<fence::Validator>>,
}

fn compile(pattern: &str, id: &str) -> io::Result<Regex> {
    RegexBuilder::new(pattern)
        .size_limit(64 * 1024)
        .dfa_size_limit(16 * 1024)
        .build()
        .map_err(|_| invalid(format!("cannot compile bounded streaming rule {id}")))
}

fn single_byte_class(hir: &Hir) -> Option<[bool; 256]> {
    let mut bytes = [false; 256];
    match hir.kind() {
        HirKind::Capture(capture) => return single_byte_class(&capture.sub),
        HirKind::Class(Class::Bytes(class)) => {
            for range in class.iter() {
                for byte in range.start()..=range.end() {
                    bytes[usize::from(byte)] = true;
                }
            }
        }
        HirKind::Class(Class::Unicode(class)) => {
            for range in class.iter() {
                if range.end() > '\u{7f}' {
                    return None;
                }
                for byte in range.start() as u8..=range.end() as u8 {
                    bytes[usize::from(byte)] = true;
                }
            }
        }
        HirKind::Literal(literal) if literal.0.len() == 1 => {
            bytes[usize::from(literal.0[0])] = true;
        }
        _ => return None,
    }
    Some(bytes)
}

fn excludes_ascii(hir: &Hir, byte: u8) -> bool {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => true,
        HirKind::Literal(literal) => !literal.0.contains(&byte),
        HirKind::Class(Class::Bytes(class)) => class
            .iter()
            .all(|range| byte < range.start() || byte > range.end()),
        HirKind::Class(Class::Unicode(class)) => class
            .iter()
            .all(|range| char::from(byte) < range.start() || char::from(byte) > range.end()),
        HirKind::Capture(capture) => excludes_ascii(&capture.sub, byte),
        HirKind::Repetition(repetition) => excludes_ascii(&repetition.sub, byte),
        HirKind::Concat(parts) | HirKind::Alternation(parts) => {
            parts.iter().all(|part| excludes_ascii(part, byte))
        }
    }
}

// A fixed byte width has a unique endpoint. Otherwise certify a terminating
// delimiter that cannot occur anywhere earlier in the head. Without this
// proof, the full regex could backtrack into another longer head alternative.
fn unique_head_end(head: &Hir) -> bool {
    if head.properties().minimum_len() == head.properties().maximum_len() {
        return true;
    }
    if character_width(head).is_some_and(|(min, max)| min == max) {
        return true;
    }
    !head_delimiters(head).is_empty() || class_delimiter(head).is_some() || prefix_free(head)
}

fn first_classes(hir: &Hir, classes: &mut Vec<Class>) -> Option<()> {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => {}
        HirKind::Literal(literal) => {
            if let Some(ch) = std::str::from_utf8(&literal.0).ok()?.chars().next() {
                classes.push(Class::Unicode(ClassUnicode::new([ClassUnicodeRange::new(
                    ch, ch,
                )])));
            }
        }
        HirKind::Class(class) => classes.push(class.clone()),
        HirKind::Capture(capture) => first_classes(&capture.sub, classes)?,
        HirKind::Repetition(repetition) => first_classes(&repetition.sub, classes)?,
        HirKind::Alternation(parts) => {
            for part in parts {
                first_classes(part, classes)?;
            }
        }
        HirKind::Concat(parts) => {
            for part in parts {
                first_classes(part, classes)?;
                if part.properties().minimum_len() != Some(0) {
                    break;
                }
            }
        }
    }
    Some(())
}

fn prefix_free(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) | HirKind::Literal(_) | HirKind::Class(_) => true,
        HirKind::Capture(capture) => prefix_free(&capture.sub),
        HirKind::Repetition(repetition) => {
            repetition.max == Some(repetition.min) && prefix_free(&repetition.sub)
        }
        HirKind::Concat(parts) => parts.iter().all(prefix_free),
        HirKind::Alternation(parts) => {
            for (index, left) in parts.iter().enumerate() {
                if !prefix_free(left) || left.properties().minimum_len() == Some(0) {
                    return false;
                }
                let mut first = Vec::new();
                if first_classes(left, &mut first).is_none() {
                    return false;
                }
                if parts[index + 1..].iter().any(|right| {
                    first.iter().any(|class| !disjoint_first(class, right))
                        && !separated_branches(left, right)
                }) {
                    return false;
                }
            }
            true
        }
    }
}

fn fixed_atoms(hir: &Hir, atoms: &mut Vec<Class>) -> Option<()> {
    if atoms.len() > MAX_WIDTH {
        return None;
    }
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => {}
        HirKind::Literal(literal) => {
            for ch in std::str::from_utf8(&literal.0).ok()?.chars() {
                atoms.push(Class::Unicode(ClassUnicode::new([ClassUnicodeRange::new(
                    ch, ch,
                )])));
            }
        }
        HirKind::Class(class) => atoms.push(class.clone()),
        HirKind::Capture(capture) => fixed_atoms(&capture.sub, atoms)?,
        HirKind::Concat(parts) => {
            for part in parts {
                fixed_atoms(part, atoms)?;
            }
        }
        HirKind::Repetition(repetition) if repetition.max == Some(repetition.min) => {
            if repetition.min as usize > MAX_WIDTH {
                return None;
            }
            for _ in 0..repetition.min {
                fixed_atoms(&repetition.sub, atoms)?;
            }
        }
        _ => return None,
    }
    Some(())
}

fn separated_branches(left: &Hir, right: &Hir) -> bool {
    let mut left_atoms = Vec::new();
    let mut right_atoms = Vec::new();
    if fixed_atoms(left, &mut left_atoms).is_none()
        || fixed_atoms(right, &mut right_atoms).is_none()
    {
        return false;
    }
    left_atoms
        .iter()
        .zip(right_atoms)
        .any(|(left, right)| disjoint_first(left, &Hir::class(right)))
}

// A fixed number of Unicode codepoints also fixes the endpoint on a given
// input, even though case folding can make its maximum byte width larger.
fn character_width(hir: &Hir) -> Option<(usize, usize)> {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => Some((0, 0)),
        HirKind::Literal(literal) => {
            let count = std::str::from_utf8(&literal.0).ok()?.chars().count();
            Some((count, count))
        }
        HirKind::Class(Class::Unicode(_)) => Some((1, 1)),
        HirKind::Class(Class::Bytes(class)) if class.iter().all(|range| range.end().is_ascii()) => {
            Some((1, 1))
        }
        HirKind::Class(_) => None,
        HirKind::Capture(capture) => character_width(&capture.sub),
        HirKind::Repetition(repetition) => {
            let (min, max) = character_width(&repetition.sub)?;
            Some((
                min.checked_mul(repetition.min as usize)?,
                max.checked_mul(repetition.max? as usize)?,
            ))
        }
        HirKind::Concat(parts) => parts.iter().try_fold((0usize, 0usize), |(min, max), part| {
            let (left, right) = character_width(part)?;
            Some((min.checked_add(left)?, max.checked_add(right)?))
        }),
        HirKind::Alternation(parts) => {
            let mut min = usize::MAX;
            let mut max = 0;
            for part in parts {
                let (left, right) = character_width(part)?;
                min = min.min(left);
                max = max.max(right);
            }
            Some((min, max))
        }
    }
}

fn class_delimiter(hir: &Hir) -> Option<[bool; 256]> {
    match hir.kind() {
        HirKind::Capture(capture) => class_delimiter(&capture.sub),
        HirKind::Class(_) => {
            let bytes = single_byte_class(hir)?;
            (!bytes[128..].iter().any(|&included| included)).then_some(bytes)
        }
        HirKind::Concat(parts) => {
            let last = parts
                .iter()
                .rposition(|part| part.properties().maximum_len() != Some(0))?;
            let delimiter = class_delimiter(&parts[last])?;
            if parts[..last].iter().any(|part| {
                delimiter
                    .iter()
                    .enumerate()
                    .any(|(byte, &included)| included && !excludes_ascii(part, byte as u8))
            }) {
                return None;
            }
            Some(delimiter)
        }
        HirKind::Alternation(parts) => {
            let delimiter = class_delimiter(parts.first()?)?;
            parts[1..]
                .iter()
                .all(|part| class_delimiter(part) == Some(delimiter))
                .then_some(delimiter)
        }
        _ => None,
    }
}

// A witness is a delimiter and a fixed number of bytes after it. Every
// alternative must share that witness to certify one possible endpoint.
fn head_delimiters(head: &Hir) -> Vec<(u8, usize)> {
    if let HirKind::Capture(capture) = head.kind() {
        return head_delimiters(&capture.sub);
    }
    if let HirKind::Alternation(branches) = head.kind() {
        let Some(first) = branches.first() else {
            return Vec::new();
        };
        let mut witnesses = head_delimiters(first);
        for branch in &branches[1..] {
            let other = head_delimiters(branch);
            witnesses.retain(|witness| other.contains(witness));
        }
        return witnesses;
    }
    if let HirKind::Literal(literal) = head.kind() {
        return literal
            .0
            .iter()
            .enumerate()
            .filter(|(offset, byte)| byte.is_ascii() && !literal.0[..*offset].contains(byte))
            .map(|(offset, &byte)| (byte, literal.0.len() - offset - 1))
            .collect();
    }
    let HirKind::Concat(parts) = head.kind() else {
        return Vec::new();
    };
    let Some(index) = parts
        .iter()
        .rposition(|part| part.properties().maximum_len() != Some(0))
    else {
        return Vec::new();
    };
    let HirKind::Literal(literal) = parts[index].kind() else {
        return Vec::new();
    };
    literal
        .0
        .iter()
        .enumerate()
        .filter(|(offset, delimiter)| {
            delimiter.is_ascii()
                && !literal.0[..*offset].contains(delimiter)
                && parts[..index]
                    .iter()
                    .all(|part| excludes_ascii(part, **delimiter))
        })
        .map(|(offset, &delimiter)| (delimiter, literal.0.len() - offset - 1))
        .collect()
}

// A conservative alphabet may include bytes that cannot form valid UTF-8.
// That only postpones the stopping point; the original regex accepts matches.
fn byte_alphabet(hir: &Hir, bytes: &mut [bool; 256]) {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => {}
        HirKind::Literal(literal) => {
            for &byte in literal.0.iter() {
                bytes[usize::from(byte)] = true;
            }
        }
        HirKind::Class(Class::Bytes(class)) => {
            for range in class.iter() {
                for byte in range.start()..=range.end() {
                    bytes[usize::from(byte)] = true;
                }
            }
        }
        HirKind::Class(Class::Unicode(class)) => {
            for range in class.iter() {
                for byte in 0u8..=127 {
                    if range.start() <= char::from(byte) && char::from(byte) <= range.end() {
                        bytes[usize::from(byte)] = true;
                    }
                }
                if range.end() > '\u{7f}' {
                    bytes[128..].fill(true);
                }
            }
        }
        HirKind::Capture(capture) => byte_alphabet(&capture.sub, bytes),
        HirKind::Repetition(repetition) => byte_alphabet(&repetition.sub, bytes),
        HirKind::Concat(parts) | HirKind::Alternation(parts) => {
            for part in parts {
                byte_alphabet(part, bytes);
            }
        }
    }
}

fn unbounded_whitespace(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Repetition(repetition) => {
            let mut bytes = [false; 256];
            byte_alphabet(&repetition.sub, &mut bytes);
            (repetition.max.is_none() && (bytes[usize::from(b' ')] || bytes[usize::from(b'\n')]))
                || unbounded_whitespace(&repetition.sub)
        }
        HirKind::Capture(capture) => unbounded_whitespace(&capture.sub),
        HirKind::Concat(parts) | HirKind::Alternation(parts) => {
            parts.iter().any(unbounded_whitespace)
        }
        _ => false,
    }
}

fn disjoint_first(class: &Class, hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => true,
        HirKind::Literal(literal) => class_width(class, &literal.0).is_none(),
        HirKind::Class(right) => match (class, right) {
            (Class::Unicode(left), Class::Unicode(right)) => left.iter().all(|left| {
                right
                    .iter()
                    .all(|right| left.end() < right.start() || right.end() < left.start())
            }),
            (Class::Bytes(left), Class::Bytes(right)) => left.iter().all(|left| {
                right
                    .iter()
                    .all(|right| left.end() < right.start() || right.end() < left.start())
            }),
            _ => false,
        },
        HirKind::Capture(capture) => disjoint_first(class, &capture.sub),
        HirKind::Repetition(repetition) => disjoint_first(class, &repetition.sub),
        HirKind::Alternation(parts) => parts.iter().all(|part| disjoint_first(class, part)),
        HirKind::Concat(parts) => {
            for part in parts {
                if !disjoint_first(class, part) {
                    return false;
                }
                if part.properties().minimum_len() != Some(0) {
                    return true;
                }
            }
            true
        }
    }
}

fn one_class(hir: &Hir) -> Option<Class> {
    match hir.kind() {
        HirKind::Class(class) => Some(class.clone()),
        HirKind::Capture(capture) => one_class(&capture.sub),
        _ => None,
    }
}

fn finite_step(hir: &Hir) -> Option<StepPlan> {
    let width = hir.properties().maximum_len()?;
    let optional_class = matches!(hir.kind(), HirKind::Repetition(repetition)
        if repetition.min == 0 && repetition.max == Some(1)
            && repetition.greedy && one_class(&repetition.sub).is_some());
    if width > MAX_WIDTH || (!unique_head_end(hir) && !optional_class) {
        return None;
    }
    Some(StepPlan::Finite {
        pattern: hir.to_string(),
        width,
    })
}

// Only certify sequences whose unbounded classes cannot consume the first
// byte of the following piece. This rules out backtracking across a segment
// boundary. The original regex still decides min counts and assertions.
fn segmented_plan(hir: &Hir) -> Option<TokenPlan> {
    let HirKind::Concat(parts) = hir.kind() else {
        return None;
    };
    let begin = parts
        .iter()
        .position(|part| part.properties().maximum_len().is_none())?;
    let head = Hir::concat(parts[..begin].to_vec());
    let width = head.properties().maximum_len()?;
    if head.properties().minimum_len()? == 0 || width > MAX_WIDTH || !unique_head_end(&head) {
        return None;
    }
    let mut steps = Vec::new();
    let mut index = begin;
    while index < parts.len() {
        if parts[index].properties().maximum_len().is_none() {
            let HirKind::Repetition(repetition) = parts[index].kind() else {
                return None;
            };
            if repetition.max.is_some() || !repetition.greedy {
                return None;
            }
            let class = one_class(&repetition.sub)?;
            if !disjoint_first(&class, &Hir::concat(parts[index + 1..].to_vec())) {
                return None;
            }
            steps.push(StepPlan::Class(class));
            index += 1;
        } else {
            let end = parts[index..]
                .iter()
                .position(|part| part.properties().maximum_len().is_none())
                .map_or(parts.len(), |relative| index + relative);
            let finite = Hir::concat(parts[index..end].to_vec());
            if finite.properties().maximum_len() != Some(0) {
                steps.push(finite_step(&finite)?);
            }
            index = end;
        }
    }
    Some(TokenPlan {
        head: head.to_string(),
        width,
        bytes: [false; 256],
        steps: Some(steps),
    })
}

// A byte outside the complete consuming alphabet cannot belong to a longer
// candidate. Whitespace-spanning forms need a different validator to avoid
// holding unrelated subsequent records behind a key name.
fn run_plan(hir: &Hir) -> Option<TokenPlan> {
    if unbounded_whitespace(hir) {
        return None;
    }
    let HirKind::Concat(parts) = hir.kind() else {
        return None;
    };
    let end = parts
        .iter()
        .position(|part| part.properties().maximum_len().is_none())?;
    let head = Hir::concat(parts[..end].to_vec());
    let width = head.properties().maximum_len()?;
    if head.properties().minimum_len()? == 0 || width > MAX_WIDTH || !unique_head_end(&head) {
        return None;
    }
    let mut bytes = [false; 256];
    byte_alphabet(hir, &mut bytes);
    if bytes.iter().all(|&allowed| allowed) {
        return None;
    }
    Some(TokenPlan {
        head: head.to_string(),
        width,
        bytes,
        steps: None,
    })
}

fn token_plan(hir: &Hir) -> Option<TokenPlan> {
    let HirKind::Concat(parts) = hir.kind() else {
        return None;
    };
    let end = parts
        .iter()
        .rposition(|part| !matches!(part.kind(), HirKind::Look(_) | HirKind::Empty))?;
    let HirKind::Repetition(repetition) = parts[end].kind() else {
        return None;
    };
    if end == 0 || repetition.max.is_some() || !repetition.greedy || repetition.min == 0 {
        return None;
    }
    let bytes = single_byte_class(&repetition.sub)?;
    let head = Hir::concat(parts[..end].to_vec());
    let width = head.properties().maximum_len()?;
    if head.properties().minimum_len()? == 0
        || width > MAX_WIDTH
        || width.checked_add(repetition.min as usize)? > MAX_TOKEN_BYTES
        || !unique_head_end(&head)
    {
        return None;
    }
    Some(TokenPlan {
        head: head.to_string(),
        width,
        bytes,
        steps: None,
    })
}

/// An ordered executor with bounded input and output windows.
///
/// Patterns are compiled here, rather than accepting opaque Regex builders:
/// builder flags are not reflected by Regex::as_str and could otherwise make
/// the inferred maximum width smaller than the actual match width.
#[derive(Debug, Clone)]
pub struct StreamingRedactor {
    rules: Arc<[Rule]>,
    index: Arc<candidate_index::Index>,
}

/// Returned only after EOF and a successful writer flush. This is a diagnostic
/// completion receipt, not a capability for a separate persistence sink.
#[derive(Debug)]
pub struct StreamCompletion {
    report: RedactionReport,
    bytes_written: u64,
}

impl StreamCompletion {
    pub fn report(&self) -> &RedactionReport {
        &self.report
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

impl StreamingRedactor {
    /// Share only the immutable default plans. Each call to `redact` owns its
    /// buffers and report. A failed initialization can be retried.
    pub fn new_default() -> io::Result<Self> {
        static DEFAULT: once_cell::sync::OnceCell<StreamingRedactor> =
            once_cell::sync::OnceCell::new();
        DEFAULT
            .get_or_try_init(|| Self::with_patterns(super::DEFAULT_RULE_PATTERNS))
            .cloned()
    }

    /// Validate every rule before compiling an executor. Empty matches,
    /// unsupported unbounded forms, excessive widths and invalid IDs fail closed.
    pub fn with_patterns(patterns: &[(&'static str, &str)]) -> io::Result<Self> {
        if patterns.len() > MAX_RULES {
            return Err(invalid("streaming redaction supports at most 50 rules"));
        }
        let mut plans = Vec::with_capacity(patterns.len());
        for &(id, pattern) in patterns {
            if id.is_empty()
                || id.len() > MAX_ID_BYTES
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            {
                return Err(invalid(
                    "streaming rule IDs must be 1..=128 ASCII identifier bytes",
                ));
            }
            if pattern.len() > MAX_PATTERN_BYTES {
                return Err(invalid(format!(
                    "streaming rule {id} exceeds the pattern-size limit"
                )));
            }
            let hir = regex_syntax::ParserBuilder::new()
                .utf8(false)
                .build()
                .parse(pattern)
                .map_err(|_| invalid(format!("invalid streaming rule {id}")))?;
            if hir
                .properties()
                .minimum_len()
                .is_none_or(|width| width == 0)
            {
                return Err(invalid(format!("streaming rule {id} must consume input")));
            }
            let fence = fence::plan(pattern, &hir);
            let linear = linear::plan(&hir);
            let token = if hir.properties().maximum_len().is_none()
                && linear.is_none()
                && fence.is_none()
            {
                Some(token_plan(&hir).or_else(|| segmented_plan(&hir)).or_else(|| run_plan(&hir)).ok_or_else(|| {
                    invalid(format!(
                        "streaming rule {id} has unsupported unbounded width; an incremental validator is required"
                    ))
                })?)
            } else {
                None
            };
            let width = fence
                .as_ref()
                .map(|plan| plan.width)
                .or_else(|| linear.as_ref().map(|plan| plan.width))
                .or_else(|| token.as_ref().map(|plan| plan.width))
                .or(hir.properties().maximum_len())
                .ok_or_else(|| invalid("streaming rule has no bounded search head"))?;
            if width > MAX_WIDTH {
                return Err(invalid(format!(
                    "streaming rule {id} exceeds the 4096-byte match window"
                )));
            }
            let finite_token = finite_token::FiniteToken::from_hir(&hir).map(Arc::new);
            plans.push((width, token, finite_token, linear, fence));
        }
        let rules = patterns
            .iter()
            .zip(plans)
            .map(
                |(&(id, pattern), (width, token, finite_token, linear, fence))| {
                    // For the Unicode counter plan this is only the search head;
                    // expanding the full repeated Unicode regex defeats its budget.
                    let search = fence
                        .as_ref()
                        .map(|plan| plan.head.as_str())
                        .or_else(|| linear.as_ref().map(|plan| plan.head.as_str()))
                        .unwrap_or(pattern);
                    let regex = compile(search, id)?;
                    let linear = linear.map(|plan| plan.compile(id)).transpose()?;
                    let fence = fence.map(|plan| plan.compile(pattern, id)).transpose()?;
                    let token = token
                        .map(|plan| {
                            Ok::<_, io::Error>(TokenTail {
                                head: compile(&plan.head, id)?,
                                bytes: plan.bytes,
                                steps: plan
                                    .steps
                                    .map(|steps| {
                                        steps
                                            .into_iter()
                                            .map(|step| match step {
                                                StepPlan::Class(class) => {
                                                    Ok(ScanStep::Class(class))
                                                }
                                                StepPlan::Finite { pattern, width } => {
                                                    Ok(ScanStep::Finite {
                                                        regex: compile(&pattern, id)?,
                                                        width,
                                                    })
                                                }
                                            })
                                            .collect::<io::Result<Vec<_>>>()
                                    })
                                    .transpose()?,
                            })
                        })
                        .transpose()?;
                    Ok(Rule {
                        id,
                        regex,
                        width,
                        token,
                        finite_token,
                        linear,
                        fence,
                    })
                },
            )
            .collect::<io::Result<Vec<_>>>()?;
        let index = Arc::new(candidate_index::Index::build(patterns, &rules)?);
        Ok(Self {
            rules: rules.into(),
            index,
        })
    }

    /// Apply rules in their original order, with bounded windows per stage.
    /// I/O errors propagate and no completion receipt is issued on failure.
    pub fn redact<R: Read, W: Write>(&self, input: R, output: W) -> io::Result<StreamCompletion> {
        frames::redact(self, input, output)
    }

    /// Index input on a scoped thread, then apply all edits in order. Use
    /// with a private staging sink: a late input error invalidates all output.
    pub fn redact_indexed<R: Read + Send, W: Write>(
        &self,
        input: R,
        output: W,
    ) -> io::Result<StreamCompletion> {
        frames::indexed(self, input, output)
    }

    /// Diagnostic predecessor: only skip the unchanged clean source prefix.
    #[doc(hidden)]
    pub fn redact_source_prefix<R: Read, W: Write>(
        &self,
        mut input: R,
        mut output: W,
    ) -> io::Result<StreamCompletion> {
        const FRAME: usize = 64 * 1024;
        let target = FRAME + self.index.lookahead;
        let mut pending = Vec::with_capacity(target);
        let mut context = Vec::with_capacity(CONTEXT);
        let mut committed = 0usize;
        let mut eof = false;
        loop {
            while !eof && pending.len() < target {
                let mut block = [0; BLOCK];
                let want = (target - pending.len()).min(BLOCK);
                let count = match input.read(&mut block[..want]) {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    result => result?,
                };
                eof = count == 0;
                pending.extend_from_slice(&block[..count]);
            }
            if pending.is_empty() {
                output.flush()?;
                return Ok(StreamCompletion {
                    report: RedactionReport {
                        bytes_scanned: committed,
                        ..Default::default()
                    },
                    bytes_written: u64::try_from(committed)
                        .map_err(|_| invalid("stream output count overflow"))?,
                });
            }
            if self.index.candidates(&pending) != 0 {
                // No earlier pass changed the emitted prefix. Seed every
                // ordered stage with the same left context and absolute base,
                // so anchors, Unicode boundaries and report offsets survive.
                let remainder = io::Cursor::new(pending).chain(input);
                let mut completion =
                    self.redact_ordered(remainder, &mut output, &context, committed)?;
                completion.bytes_written = completion
                    .bytes_written
                    .checked_add(
                        u64::try_from(committed)
                            .map_err(|_| invalid("stream output count overflow"))?,
                    )
                    .ok_or_else(|| invalid("stream output count overflow"))?;
                return Ok(completion);
            }
            let count = pending.len().min(FRAME);
            output.write_all(&pending[..count])?;
            if count >= CONTEXT {
                context.clear();
                context.extend_from_slice(&pending[count - CONTEXT..count]);
            } else {
                context.extend_from_slice(&pending[..count]);
                let remove = context.len().saturating_sub(CONTEXT);
                context.drain(..remove);
            }
            committed = committed
                .checked_add(count)
                .ok_or_else(|| invalid("stream input count overflow"))?;
            pending.copy_within(count.., 0);
            pending.truncate(pending.len() - count);
        }
    }

    fn redact_ordered<R: Read, W: Write>(
        &self,
        input: R,
        mut output: W,
        context: &[u8],
        committed: usize,
    ) -> io::Result<StreamCompletion> {
        let mut state = Stats::new(self.rules.len());
        state.input_bytes = committed;
        let stats = Arc::new(Mutex::new(state));
        let mut reader: Box<dyn Read + '_> = Box::new(CountInput {
            input,
            stats: stats.clone(),
        });
        for (index, rule) in self.rules.iter().enumerate() {
            let mut stage = Stage::new(reader, rule, index, stats.clone());
            stage.buffer.extend_from_slice(context);
            stage.context = context.len();
            stage.base = committed - context.len();
            reader = Box::new(stage);
        }
        let bytes_written = io::copy(&mut reader, &mut output)?;
        output.flush()?;
        drop(reader);
        finish(&stats, bytes_written)
    }
}

fn finish(stats: &Mutex<Stats>, bytes_written: u64) -> io::Result<StreamCompletion> {
    let mut state = lock(stats)?;
    let mut report = RedactionReport {
        bytes_scanned: state.input_bytes,
        ..Default::default()
    };
    for stage in std::mem::take(&mut state.stages) {
        report.bytes_redacted = report
            .bytes_redacted
            .checked_add(stage.bytes_redacted)
            .ok_or_else(|| invalid("stream redaction byte counter overflow"))?;
        let take = (MAX_REDACTION_MATCH_SAMPLES - report.matches.len()).min(stage.matches.len());
        report.dropped_matches = report
            .dropped_matches
            .saturating_add(stage.match_count() - take);
        report.matches.extend(stage.matches.into_iter().take(take));
    }
    Ok(StreamCompletion {
        report,
        bytes_written,
    })
}

fn rule_has_effect(rule: &Rule, input: &[u8]) -> bool {
    let stats = Arc::new(Mutex::new(Stats::new(1)));
    let mut stage = Stage::new(Box::new(input), rule, 0, stats.clone());
    if io::copy(&mut stage, &mut io::sink()).is_err() {
        return true;
    }
    lock(&stats).map_or(true, |stats| stats.stages[0].match_count() != 0)
}

fn lock(stats: &Mutex<Stats>) -> io::Result<MutexGuard<'_, Stats>> {
    stats
        .lock()
        .map_err(|_| io::Error::other("stream redaction statistics are unavailable"))
}

struct CountInput<R> {
    input: R,
    stats: Arc<Mutex<Stats>>,
}

impl<R: Read> Read for CountInput<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let count = self.input.read(output)?;
        let mut stats = lock(&self.stats)?;
        stats.input_bytes = stats
            .input_bytes
            .checked_add(count)
            .ok_or_else(|| invalid("stream input byte counter overflow"))?;
        Ok(count)
    }
}

struct Stage<'a> {
    input: Box<dyn Read + 'a>,
    rule: Rule,
    stats: Arc<Mutex<Stats>>,
    index: usize,
    buffer: Vec<u8>,
    context: usize,
    base: usize,
    ready: Vec<u8>,
    ready_at: usize,
    placeholder: Vec<u8>,
    eof: bool,
    evidence: Option<frames::Evidence>,
}

fn class_width(class: &Class, bytes: &[u8]) -> Option<usize> {
    let &first = bytes.first()?;
    match class {
        Class::Bytes(class) => class
            .iter()
            .any(|range| range.start() <= first && first <= range.end())
            .then_some(1),
        Class::Unicode(class) => {
            let width = match first {
                0..=0x7f => 1,
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => return None,
            };
            let ch = std::str::from_utf8(bytes.get(..width)?)
                .ok()?
                .chars()
                .next()?;
            class
                .ranges()
                .binary_search_by(|range| {
                    if range.end() < ch {
                        std::cmp::Ordering::Less
                    } else if range.start() > ch {
                        std::cmp::Ordering::Greater
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .is_ok()
                .then_some(width)
        }
    }
}

impl Stage<'_> {
    fn new<'a>(
        input: Box<dyn Read + 'a>,
        rule: &Rule,
        index: usize,
        stats: Arc<Mutex<Stats>>,
    ) -> Stage<'a> {
        Stage {
            input,
            rule: rule.clone(),
            stats,
            index,
            // Most stages pass frames through without ever scanning them.
            // Grow their windows only when a candidate needs this rule.
            buffer: Vec::with_capacity(CONTEXT),
            context: 0,
            base: 0,
            ready: Vec::new(),
            ready_at: 0,
            placeholder: format!("<REDACTED:{}>", rule.id).into_bytes(),
            eof: false,
            evidence: None,
        }
    }

    fn read_more(&mut self) -> io::Result<()> {
        let mut block = [0; BLOCK];
        let count = loop {
            match self.input.read(&mut block) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => break result?,
            }
        };
        self.eof = count == 0;
        if self.buffer.len().saturating_add(count) > MAX_WINDOW_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "streaming redaction window exceeded; no completion issued",
            ));
        }
        self.buffer
            .try_reserve_exact(count)
            .map_err(|_| io::Error::other("cannot allocate streaming redaction window"))?;
        self.buffer.extend_from_slice(&block[..count]);
        if let Some(evidence) = &mut self.evidence {
            evidence.append(count)?;
        }
        Ok(())
    }

    // The head endpoint is certified at construction. Read the complete run
    // before allowing the original regex to decide trailing assertions and
    // greedy backtracking; a temporary buffer edge must never act as EOF.
    fn token_match(&mut self, start: usize, head_end: usize) -> io::Result<Option<usize>> {
        let steps = self
            .rule
            .token
            .as_ref()
            .and_then(|token| token.steps.clone());
        let end = if let Some(steps) = steps {
            let Some(end) = self.segmented_end(start, head_end, &steps)? else {
                return Ok(None);
            };
            end
        } else {
            let mut end = head_end;
            loop {
                let token = self
                    .rule
                    .token
                    .as_ref()
                    .ok_or_else(|| io::Error::other("missing streaming token plan"))?;
                while end < self.buffer.len() && token.bytes[usize::from(self.buffer[end])] {
                    end += 1;
                    if end - start > MAX_TOKEN_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "streaming token exceeds 16384 bytes; no completion issued",
                        ));
                    }
                }
                if end < self.buffer.len() || self.eof {
                    break;
                }
                self.read_more()?;
            }
            end
        };
        while !self.eof && self.buffer.len() - end < CONTEXT {
            self.read_more()?;
        }
        let hit = self
            .rule
            .regex
            .find_at(&self.buffer, start)
            .filter(|hit| hit.start() == start);
        if hit.is_some_and(|hit| hit.end() > end) {
            return Err(io::Error::other("streaming token proof violated"));
        }
        Ok(hit.map(|hit| hit.end()))
    }

    fn segmented_end(
        &mut self,
        start: usize,
        mut end: usize,
        steps: &[ScanStep],
    ) -> io::Result<Option<usize>> {
        for step in steps {
            match step {
                ScanStep::Class(class) => loop {
                    while !self.eof && self.buffer.len() - end < CONTEXT {
                        self.read_more()?;
                    }
                    let Some(width) = class_width(class, &self.buffer[end..]) else {
                        break;
                    };
                    end += width;
                    self.check_token_budget(start, end)?;
                },
                ScanStep::Finite { regex, width } => {
                    while !self.eof && self.buffer.len() - end < width + CONTEXT {
                        self.read_more()?;
                    }
                    let Some(hit) = regex
                        .find_at(&self.buffer, end)
                        .filter(|hit| hit.start() == end)
                    else {
                        return Ok(None);
                    };
                    end = hit.end();
                    self.check_token_budget(start, end)?;
                }
            }
        }
        Ok(Some(end))
    }

    fn check_token_budget(&self, start: usize, end: usize) -> io::Result<()> {
        if end - start > MAX_TOKEN_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "streaming token exceeds 16384 bytes; no completion issued",
            ));
        }
        Ok(())
    }

    fn consume(&mut self, end: usize) -> io::Result<()> {
        if let Some(evidence) = &mut self.evidence {
            evidence.consume(end - self.context)?;
        }
        self.context = end;
        Ok(())
    }

    // Advance a cursor for individual matches; move the retained overlap
    // only when refilling a block. Dense matches must not copy 4 KiB each.
    fn compact(&mut self) -> io::Result<()> {
        let remove = self.context.saturating_sub(CONTEXT);
        if remove == 0 {
            return Ok(());
        }
        self.base = self
            .base
            .checked_add(remove)
            .ok_or_else(|| invalid("stream match offset overflow"))?;
        self.buffer.copy_within(remove.., 0);
        self.buffer.truncate(self.buffer.len() - remove);
        self.context -= remove;
        Ok(())
    }

    fn find_candidate(&self, before: usize) -> Option<(usize, usize)> {
        if let Some(token) = &self.rule.finite_token {
            return token.find(&self.buffer, self.context, before, &self.rule.regex);
        }
        let search = self
            .rule
            .token
            .as_ref()
            .map_or(&self.rule.regex, |token| &token.head);
        search
            .find_at(&self.buffer, self.context)
            .filter(|hit| hit.start() < before)
            .map(|hit| (hit.start(), hit.end()))
    }

    // Finite tokens have final endpoints and need no more input. Batch
    // their reports and evidence updates without holding a lock across I/O.
    fn emit_matches(&mut self, mut start: usize, mut end: usize, safe: usize) -> io::Result<()> {
        let mut cursor = self.context;
        let mut stats = lock(&self.stats)?;
        let aggregate = self.rule.finite_token.is_some() && stats.samples_full_for(self.index);
        let mut count = 0;
        let mut bytes = 0;
        loop {
            if aggregate {
                // These matches begin with an ASCII word, so none can start
                // with a placeholder. Disjoint spans fit in the input window.
                self.ready.extend_from_slice(&self.buffer[cursor..start]);
                self.ready.extend_from_slice(&self.placeholder);
                count += 1;
                bytes += end - start;
            } else if self.buffer[start..end].starts_with(b"<REDACTED:") {
                // Consume the skipped match in full to preserve non-overlap.
                self.ready.extend_from_slice(&self.buffer[cursor..end]);
            } else {
                self.ready.extend_from_slice(&self.buffer[cursor..start]);
                self.ready.extend_from_slice(&self.placeholder);
                stats.record(
                    self.index,
                    self.rule.id,
                    self.base
                        .checked_add(start)
                        .ok_or_else(|| invalid("stream match offset overflow"))?,
                    self.base
                        .checked_add(end)
                        .ok_or_else(|| invalid("stream match offset overflow"))?,
                )?;
            }
            cursor = end;
            let Some(token) = &self.rule.finite_token else {
                break;
            };
            if cursor >= safe || self.ready.len() >= BLOCK {
                break;
            }
            // Bound the plain-text gap as well as expansion by placeholders.
            let before = safe.min(cursor + (BLOCK - self.ready.len()));
            let Some(hit) = token.find(&self.buffer, cursor, before, &self.rule.regex) else {
                self.ready.extend_from_slice(&self.buffer[cursor..before]);
                cursor = before;
                break;
            };
            (start, end) = hit;
        }
        if aggregate {
            self.base
                .checked_add(cursor)
                .ok_or_else(|| invalid("stream match offset overflow"))?;
            stats.record_unsampled(self.index, count, bytes)?;
        }
        drop(stats);
        self.consume(cursor)
    }

    fn fill(&mut self) -> io::Result<bool> {
        self.ready.clear();
        self.ready_at = 0;
        if let Some(evidence) = &mut self.evidence {
            evidence.ready_mask = 0;
        }
        loop {
            if self.context > BLOCK {
                self.compact()?;
            }
            let pending = self.buffer.len() - self.context;
            if self.eof && pending == 0 {
                return Ok(false);
            }
            if !self.eof && pending <= self.rule.width + CONTEXT {
                self.compact()?;
                self.read_more()?;
                continue;
            }
            // Keep enough right context for a complete maximum-width match
            // plus a full Unicode codepoint. Buffer boundaries are not EOF.
            let safe = if self.eof {
                self.buffer.len()
            } else {
                self.buffer.len() - self.rule.width - CONTEXT
            };
            let candidate = self.find_candidate(safe);
            if let Some((start, head_end)) = candidate {
                if start - self.context > BLOCK {
                    // A failed long candidate can leave a large certified
                    // clean prefix. Release it before spending a new token's
                    // window, preserving the pending candidate for next fill.
                    self.ready
                        .extend_from_slice(&self.buffer[self.context..start]);
                    self.consume(start)?;
                    return Ok(true);
                }
                let hit_end = if let Some(validator) = self.rule.fence.clone() {
                    let mut candidate = validator.candidate(start, head_end);
                    loop {
                        match candidate.advance(&self.buffer, self.eof)? {
                            fence::Progress::NeedMore => self.read_more()?,
                            fence::Progress::Done(end) => break end,
                        }
                    }
                } else if let Some(validator) = self.rule.linear.clone() {
                    let mut candidate = validator.candidate(start);
                    loop {
                        match candidate.advance(&self.buffer, self.eof)? {
                            linear::Progress::NeedMore => self.read_more()?,
                            linear::Progress::Done(end) => break end,
                        }
                    }
                } else if self.rule.token.is_some() {
                    self.token_match(start, head_end)?
                } else {
                    Some(head_end)
                };
                let Some(end) = hit_end else {
                    let next = start + 1;
                    self.ready
                        .extend_from_slice(&self.buffer[self.context..next]);
                    self.consume(next)?;
                    return Ok(true);
                };
                self.emit_matches(start, end, safe)?;
            } else {
                self.ready
                    .extend_from_slice(&self.buffer[self.context..safe]);
                self.consume(safe)?;
            }
            return Ok(true);
        }
    }
}

impl Read for Stage<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let mut copied = 0;
        // Coalesce small replacement fragments into the caller's block. A
        // one-match short read propagates through every downstream stage and
        // otherwise turns dense input into millions of tiny buffer appends.
        while copied < output.len() {
            if self.ready_at == self.ready.len() && !self.fill()? {
                break;
            }
            let count = (output.len() - copied).min(self.ready.len() - self.ready_at);
            output[copied..copied + count]
                .copy_from_slice(&self.ready[self.ready_at..self.ready_at + count]);
            self.ready_at += count;
            copied += count;
        }
        Ok(copied)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::{RedactionRule, Redactor},
        *,
    };

    struct ShortReads<'a> {
        bytes: &'a [u8],
        limit: usize,
    }

    impl Read for ShortReads<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = buffer.len().min(self.limit).min(self.bytes.len());
            buffer[..count].copy_from_slice(&self.bytes[..count]);
            self.bytes = &self.bytes[count..];
            Ok(count)
        }
    }

    fn compare(patterns: &[(&'static str, &str)], input: &[u8], chunk: usize) {
        let stream = StreamingRedactor::with_patterns(patterns).unwrap();
        let oracle = make_oracle(patterns);
        compare_prepared(&stream, &oracle, input, chunk);
    }

    #[test]
    fn indexed_groups_preserve_reports_and_propagate_read_failures() {
        let engine = StreamingRedactor::new_default().unwrap();
        let mut input = vec![b' '; 128 * 1024 - 2];
        input.extend_from_slice(&b"ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789! ".repeat(16000));
        input.extend_from_slice(&[b' '; 4097]);
        let mut expected = Vec::new();
        let mut output = Vec::new();
        let single = engine.redact(input.as_slice(), &mut expected).unwrap();
        let indexed = engine
            .redact_indexed(
                ShortReads {
                    bytes: &input,
                    limit: 47,
                },
                &mut output,
            )
            .unwrap();
        assert_eq!(indexed.report(), single.report());
        assert_eq!(output, expected);
        struct Fault;
        impl Read for Fault {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("late read failure"))
            }
        }
        let error = engine
            .redact_indexed(input.as_slice().chain(Fault), io::sink())
            .unwrap_err();
        assert_eq!(error.to_string(), "late read failure");
    }

    #[test]
    fn dense_spans_preserve_sample_priority_and_variable_width_counts() {
        let mut input = b"ALT_XY! ALT_12345! ".repeat(2000);
        input.extend_from_slice(&b"PREF_AB ALT_XY PREF_12345 ALT_12345! ".repeat(2400));
        compare(
            &[
                ("first", r"\bPREF_[A-Z0-9]{2,5}\b"),
                ("second", r"\bALT_[A-Z0-9]{2,5}\b"),
            ],
            &input,
            113,
        );
    }

    fn make_oracle(patterns: &[(&'static str, &str)]) -> Redactor {
        Redactor::with_rules(
            patterns
                .iter()
                .map(|&(id, pattern)| RedactionRule {
                    id,
                    regex: Regex::new(pattern).unwrap(),
                    replacement: id,
                })
                .collect(),
        )
    }

    fn compare_prepared(stream: &StreamingRedactor, oracle: &Redactor, input: &[u8], chunk: usize) {
        let (expected, report) = oracle.redact(input);
        let mut actual = Vec::new();
        let receipt = stream
            .redact(
                ShortReads {
                    bytes: input,
                    limit: chunk,
                },
                &mut actual,
            )
            .unwrap();
        assert_eq!(actual, expected.bytes(), "chunk {chunk}");
        assert_eq!(receipt.report(), &report, "chunk {chunk}");
        assert_eq!(receipt.bytes_written(), actual.len() as u64);
    }

    #[test]
    fn shared_defaults_keep_concurrent_reports_and_custom_plans_separate() {
        let engine = StreamingRedactor::new_default().unwrap();
        let other = StreamingRedactor::new_default().unwrap();
        assert!(Arc::ptr_eq(&engine.rules, &other.rules));
        assert!(Arc::ptr_eq(&engine.index, &other.index));
        let custom = StreamingRedactor::with_patterns(&[("custom", "clean")]).unwrap();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let token = b"ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
                let mut out = Vec::new();
                let receipt = engine.redact(&token[..], &mut out).unwrap();
                assert_eq!(receipt.report().match_count(), 1);
                assert_eq!(out, b"<REDACTED:github-token>");
            });
            for (plan, expected) in [(&other, 0), (&custom, 1)] {
                let receipt = plan.redact(&b"clean"[..], io::sink()).unwrap();
                assert_eq!(receipt.report().match_count(), expected);
            }
            worker.join().unwrap();
        });
    }

    #[test]
    fn deterministic_mixed_inputs_preserve_ordered_bytes_and_report_offsets() {
        let patterns = [
            ("token", r"\bTOKEN[A-Z_-]{2,}\b"),
            (
                "assignment",
                r#"(?i)(?:password|passwd)\s*[:=]\s*['"]?[a-z]{3,}['"]?"#,
            ),
            ("middle", r"BEGIN[0-9]+END"),
            ("fold", r"(?i:k{1,4})"),
            ("replacement", r"REDACTED:[a-z]+"),
        ];
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        let oracle = Redactor::with_rules(
            stream
                .rules
                .iter()
                .map(|rule| RedactionRule {
                    id: rule.id,
                    regex: rule.regex.clone(),
                    replacement: rule.id,
                })
                .collect(),
        );
        let pieces: &[&[u8]] = &[
            b"TOKENAB-- ",
            b"TOKENA ",
            b"BEGIN123END",
            b"BEGIN9noEND ",
            b"password:abc ",
            b"passwd='abcdef' ",
            b"password: ",
            b"xyz\n",
            "\u{2003}中 KK ".as_bytes(),
            b"\xff\xfe ",
            b"<REDACTED:token>",
        ];
        let mut seed = 0x1234_5678u64;
        for case in 0..1000 {
            let mut input = Vec::new();
            for _ in 0..24 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                input.extend_from_slice(pieces[(seed >> 32) as usize % pieces.len()]);
            }
            compare_prepared(&stream, &oracle, &input, 1 + case % 37);
        }
    }

    #[test]
    fn discord_unicode_counters_and_greedy_boundary_backtracking_match_oracle() {
        let pattern = super::super::DEFAULT_RULE_PATTERNS
            .iter()
            .find(|(id, _)| *id == "discord-bot-token")
            .unwrap()
            .1;
        let patterns = [("discord-bot-token", pattern)];
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        assert!(
            stream.rules[0].linear.is_some(),
            "must not expand the Unicode NFA"
        );
        let oracle = make_oracle(&patterns);
        let first = format!("N{}", "١".repeat(23));
        let middle = "文a_β9-";
        let valid = format!("{first}.{middle}.{}---", "字".repeat(27));
        let too_short_boundary = format!("{first}.{middle}.{}-", "字".repeat(26));
        let input = format!(" {valid} / {too_short_boundary} / 中{valid} / {valid}Z \n");
        for chunk in 1..=40 {
            compare_prepared(&stream, &oracle, input.as_bytes(), chunk);
        }
        let mut input = vec![b' '; BLOCK - 9];
        input.extend_from_slice(valid.as_bytes());
        input.extend_from_slice(b"\xff ");
        input.extend_from_slice(valid.as_bytes());
        for chunk in [1, 7, BLOCK - 1, BLOCK] {
            compare_prepared(&stream, &oracle, &input, chunk);
        }
    }

    #[test]
    fn linear_unicode_counts_and_absolute_assertions_survive_every_read_boundary() {
        let patterns = [("unicode", r"\bR[\w-]{2}\.[\w-]{3,}\b")];
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        let oracle = make_oracle(&patterns);
        let input = "R文β.a\u{301}\u{200d}-- R文β.ab- R文β.abc- R文β.ab-字 R文β.abc中 !";
        for chunk in 1..=input.len() {
            compare_prepared(&stream, &oracle, input.as_bytes(), chunk);
        }
        for pattern in [r"\AX[\w-]{2}\.[\w-]{3,}\z", r"(?m)^X[\w-]{2}\.[\w-]{3,}$"] {
            let patterns = [("anchors", pattern)];
            let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
            let oracle = make_oracle(&patterns);
            let mut input = b"Xab.abc-\n".repeat(900);
            input.extend_from_slice("X文β.字字字".as_bytes());
            for chunk in [1, 7, BLOCK] {
                compare_prepared(&stream, &oracle, &input, chunk);
            }
        }
    }

    #[test]
    fn linear_unicode_tail_respects_byte_budget_and_never_truncates_a_secret() {
        let patterns = [("unicode", r"X\w{2}\.[\w-]{3,}\b")];
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        let oracle = make_oracle(&patterns);
        let input = format!("Xab.{} ", "字".repeat(5000));
        compare_prepared(&stream, &oracle, input.as_bytes(), 3);
        let input = format!("Xab.{} ", "字".repeat(6000));
        for chunk in [1, 17, BLOCK] {
            let mut output = Vec::new();
            let error = stream
                .redact(
                    ShortReads {
                        bytes: input.as_bytes(),
                        limit: chunk,
                    },
                    &mut output,
                )
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(output.is_empty());
        }
    }

    fn private_patterns() -> Vec<(&'static str, &'static str)> {
        super::super::DEFAULT_RULE_PATTERNS
            .iter()
            .copied()
            .filter(|(id, _)| {
                matches!(
                    *id,
                    "google-service-account-private-key" | "private-key-pem"
                )
            })
            .collect()
    }

    #[test]
    fn private_key_fences_preserve_lazy_body_greedy_headers_and_json_priority() {
        let patterns = private_patterns();
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        assert!(stream.rules.iter().all(|rule| rule.fence.is_some()));
        let oracle = make_oracle(&patterns);
        let begin = "-----BEGIN RSA PRIVATE KEY-----";
        let end = "-----END RSA PRIVATE KEY-----";
        let input = format!(
            "before {begin}\nbody\n{end} then {end}\n\
             {{\"private_key\"\u{2003}:\u{85}\"{begin}\\nbody\\n{end}\\n\",\"ordinary\":1}}\n\
             \"private_key\":\"{begin} body {end} extra {end}\" trailing {end}\n\
             \"private_key\":\"{begin} body \\\" escaped quote {end}\"\n"
        );
        for chunk in 1..=40 {
            compare_prepared(&stream, &oracle, input.as_bytes(), chunk);
        }
        for offset in BLOCK - 15..=BLOCK + 2 {
            let mut bytes = vec![b' '; offset];
            bytes.extend_from_slice(input.as_bytes());
            compare_prepared(&stream, &oracle, &bytes, BLOCK);
        }
    }

    #[test]
    fn invalid_private_key_heads_do_not_hold_later_valid_candidates() {
        let patterns = private_patterns();
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        let oracle = make_oracle(&patterns);
        let input = concat!(
            "-----BEGIN lowercase is not a header\n",
            "\"private_key\": \"ordinary text\" \"private_key\" = \"not JSON\"\n",
            "-----BEGIN RSA PRIVATE KEY-----\nbody\n-----END RSA PRIVATE KEY-----\n",
            "\"private_key\": \"-----BEGIN RSA PRIVATE KEY-----body-----END RSA PRIVATE KEY-----\"\n"
        );
        for chunk in [1, 3, 19, BLOCK] {
            compare_prepared(&stream, &oracle, input.as_bytes(), chunk);
        }
        // Changing the built-in pattern invalidates the fence proof.
        let altered = format!("{}.*", patterns[0].1);
        assert!(StreamingRedactor::with_patterns(&[("custom", &altered)]).is_err());
    }

    #[test]
    fn private_key_eof_and_budget_failures_never_issue_completion_or_raw_fallback() {
        let patterns = private_patterns();
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        let oracle = make_oracle(&patterns);
        for json in [false, true] {
            let head = if json {
                "\"private_key\": \"-----BEGIN RSA PRIVATE KEY-----"
            } else {
                "-----BEGIN RSA PRIVATE KEY-----"
            };
            let close = if json {
                "-----END RSA PRIVATE KEY-----\""
            } else {
                "-----END RSA PRIVATE KEY-----"
            };
            let valid = format!("{head}{}{close}", "a".repeat(8000));
            compare_prepared(&stream, &oracle, valid.as_bytes(), 7);
            for body in ["a".repeat(99), "a".repeat(MAX_TOKEN_BYTES + 1)] {
                let incomplete = format!("{head}{body}");
                for chunk in [1, 17, BLOCK] {
                    let mut output = Vec::new();
                    let error = stream
                        .redact(
                            ShortReads {
                                bytes: incomplete.as_bytes(),
                                limit: chunk,
                            },
                            &mut output,
                        )
                        .unwrap_err();
                    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                    assert!(output.is_empty());
                }
            }
        }
    }

    #[test]
    fn json_private_keys_stay_within_each_field_and_do_not_wait_for_eof() {
        let patterns = private_patterns()
            .into_iter()
            .filter(|(id, _)| *id == "google-service-account-private-key")
            .collect::<Vec<_>>();
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        let oracle = make_oracle(&patterns);
        let field = concat!(
            "\"private_key\":\"-----BEGIN RSA PRIVATE KEY-----",
            "body-----END RSA PRIVATE KEY-----\""
        );
        let input = format!("{{{field}}}\n{{{field}}}");
        let (_, report) = oracle.redact(input.as_bytes());
        assert_eq!(report.match_count(), 2);
        assert_eq!(report.matches[0].start, 1);
        assert_eq!(
            report.matches[0].end,
            1 + field.len(),
            "the first field must end at its own closing quote"
        );
        for chunk in [1, 3, 17, BLOCK] {
            compare_prepared(&stream, &oracle, input.as_bytes(), chunk);
        }
        let following_text = format!("{field}{}", " ".repeat(MAX_TOKEN_BYTES * 2));
        compare_prepared(&stream, &oracle, following_text.as_bytes(), 7);
    }

    #[test]
    fn json_private_key_escape_parity_and_unclosed_fields_are_explicit() {
        let patterns = private_patterns()
            .into_iter()
            .filter(|(id, _)| *id == "google-service-account-private-key")
            .collect::<Vec<_>>();
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        let oracle = make_oracle(&patterns);
        let begin = "-----BEGIN RSA PRIVATE KEY-----";
        let end = "-----END RSA PRIVATE KEY-----";
        for body in [
            r#"body \"quoted\" tail"#,
            r#"body \\ tail"#,
            r#"body \\\"quoted\" tail"#,
        ] {
            let input = format!("\"private_key\":\"{begin}{body}{end}\" following \"ordinary\":1");
            let (_, report) = oracle.redact(input.as_bytes());
            assert_eq!(report.match_count(), 1);
            for chunk in 1..=12 {
                compare_prepared(&stream, &oracle, input.as_bytes(), chunk);
            }
        }
        let input =
            format!("\"private_key\":\"{begin}body\"\n\"private_key\":\"{begin}body{end}\"");
        let mut output = Vec::new();
        assert_eq!(
            stream
                .redact(input.as_bytes(), &mut output)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(
            output.is_empty(),
            "an unclosed key must not consume the next field as its terminator"
        );
    }

    #[test]
    fn every_chunk_boundary_preserves_bytes_and_reports() {
        let patterns = [("key", r"\bKEY[0-9]{2,8}\b"), ("second", "OTHER")];
        let input = "边界 KEY123 OTHER 中文KEY22 KEY33中文 KEY123456789 KEY99\n";
        for chunk in 1..=input.len() {
            compare(&patterns, input.as_bytes(), chunk);
        }
        compare(&patterns, b"\xff KEY123 \xfe KEY99", 1);
    }

    #[test]
    fn ordered_replacements_can_create_later_matches() {
        let patterns = [("first", "SECRET"), ("second", "REDACTED:first")];
        for chunk in 1..=32 {
            compare(&patterns, b"prefix SECRET more SECRET suffix", chunk);
        }
    }

    #[test]
    fn greedy_lazy_and_unicode_case_folding_use_proven_byte_widths() {
        let patterns = [
            ("lazy", r"A.{0,20}?Z"),
            ("fold", r"(?i:k{4})"),
            ("greedy", r"Q[0-9]{1,8}"),
        ];
        let mut input = vec![b' '; BLOCK - 3];
        input.extend_from_slice("AoneZtwoZ KKKK Q123456789 tail".as_bytes());
        for chunk in [1, 3, 31, BLOCK] {
            compare(&patterns, &input, chunk);
        }
    }

    #[test]
    fn terminal_tokens_preserve_greedy_backtracking_and_unicode_boundaries() {
        let patterns = [("token", r"\bTOKEN[A-Za-z0-9_-]{3,}\b")];
        let input = "TOKENabc-- TOKENab TOKENabc中文 TOKENabc-中 TOKEN-abc TOKEN123\n";
        for chunk in 1..=input.len() {
            compare(&patterns, input.as_bytes(), chunk);
        }
        let mut input = vec![b' '; BLOCK - 3];
        input.extend_from_slice(b"TOKEN");
        input.extend(vec![b'a'; 8192]);
        input.extend_from_slice("-中文 TOKENz99 ".as_bytes());
        for chunk in [1, 17, BLOCK - 1, BLOCK] {
            compare(&patterns, &input, chunk);
        }
    }

    #[test]
    fn delimited_variable_heads_and_ordered_token_replacements_match_oracle() {
        let patterns = [
            ("git", r"\bg(?:lpat|ldt)-[A-Za-z0-9_-]{4,}\b"),
            ("telegram", r"\b\d{8,11}:[A-Za-z0-9_-]{3,}\b"),
            ("created", r"REDACTED:[a-z]+"),
        ];
        let input = "gldt-abc- glpat-abc123 12345678:abcdef １２３４５６７８:abc glpat-xy\n";
        for chunk in 1..=input.len() {
            compare(&patterns, input.as_bytes(), chunk);
        }
        compare(
            &[("one", "SECRET"), ("two", "REDACTED:[a-z]+")],
            b"SECRET SECRET",
            1,
        );
    }

    #[test]
    fn overlong_token_fails_without_completion_or_raw_fallback() {
        let stream = StreamingRedactor::with_patterns(&[("token", "TOKEN[a-z]+")]).unwrap();
        let mut input = b"TOKEN".to_vec();
        input.extend(vec![b'a'; MAX_TOKEN_BYTES - 5]);
        compare(&[("token", "TOKEN[a-z]+")], &input, 13);
        input.push(b'a');
        for chunk in [1, 17, BLOCK] {
            let mut output = Vec::new();
            let error = stream
                .redact(
                    ShortReads {
                        bytes: &input,
                        limit: chunk,
                    },
                    &mut output,
                )
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(output.is_empty());
        }
    }

    #[test]
    fn complex_default_rules_match_oracle_with_unicode_whitespace_and_false_starts() {
        let super::super::RedactionRuleSet::Compiled(defaults) = &*super::super::DEFAULT_RULES
        else {
            panic!("default rules must compile");
        };
        let ids = [
            "aws-secret-access-key",
            "jwt",
            "credential-uri",
            "sendgrid-api-key",
            "cloudflare-bearer",
            "env-password-assignment",
        ];
        let patterns = defaults
            .iter()
            .filter(|rule| ids.contains(&rule.id))
            .map(|rule| (rule.id, rule.regex.as_str()))
            .collect::<Vec<_>>();
        let body = format!(
            "aws_secret_access_key\u{2003}:\u{85}{}; secret_access_key: short\n\
             Authorization:\u{2003}Bearer\u{a0}{}\n\
             paſſword = \"{}\"; password=short;\n\
             eyJ{}.{}.{} SG.{}.{}\n\
             mysql://alice:pw@例子.example/db postgres://user@db.invalid\n",
            "A".repeat(40),
            "B".repeat(40),
            "q".repeat(35),
            "a".repeat(12),
            "b".repeat(13),
            "c".repeat(14),
            "x".repeat(24),
            "y".repeat(43),
        );
        for chunk in 1..=24 {
            compare(&patterns, body.as_bytes(), chunk);
        }
        let mut input = vec![b' '; BLOCK - 9];
        input.extend_from_slice(body.as_bytes());
        input.extend_from_slice(b"\xff password=abcdefghijklmnopqrstuvwxyz0123456789\xfe");
        for chunk in [1, 11, BLOCK - 1, BLOCK] {
            compare(&patterns, &input, chunk);
        }
    }

    #[test]
    fn conservative_runs_and_lazy_suffixes_keep_original_match_selection() {
        let patterns = [("middle", r"TOKEN[0-9]+END"), ("lazy", r"LAZY[0-9]+?")];
        let input = b"TOKEN123END TOKEN7NO TOKEN123END999END LAZY12345 TOKEN0END";
        for chunk in 1..=input.len() {
            compare(&patterns, input, chunk);
        }
        // The first branch is a proper prefix of the second. A head scanner
        // must not freeze the shorter branch and miss the valid longer one.
        assert!(
            StreamingRedactor::with_patterns(&[("ambiguous", r"(?:pass|password)\s*:[a-z]+")])
                .is_err()
        );
    }

    #[test]
    fn failed_long_candidate_does_not_spend_the_next_candidates_window() {
        let patterns = [("middle", r"T[0-9]+END")];
        let mut input = b"T".to_vec();
        input.extend(vec![b'1'; 15_000]);
        input.extend_from_slice(b"X T");
        input.extend(vec![b'2'; 15_000]);
        input.extend_from_slice(b"END.");
        for chunk in [1, 17, BLOCK] {
            compare(&patterns, &input, chunk);
        }
    }

    #[test]
    fn assignment_completion_does_not_wait_for_the_next_record() {
        let patterns = [("assignment", r"(?i)password\s*:\s*[A-Za-z0-9]{32}")];
        let mut input = b"password:".to_vec();
        input.extend_from_slice(&[b'a'; 32]);
        input.extend(vec![b' '; MAX_TOKEN_BYTES * 2]);
        compare(&patterns, &input, 17);
        let mut input = b"password".to_vec();
        input.extend(vec![b' '; MAX_TOKEN_BYTES + 1]);
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        let mut output = Vec::new();
        assert_eq!(
            stream
                .redact(input.as_slice(), &mut output)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(output.is_empty());
    }

    #[test]
    fn default_rule_audit_exposes_the_stateful_work_still_required() {
        let super::super::RedactionRuleSet::Compiled(rules) = &*super::super::DEFAULT_RULES else {
            panic!("default rules must compile for the audit");
        };
        let mut finite = 0;
        let mut supported = Vec::new();
        let mut unsupported = Vec::new();
        for rule in rules.iter() {
            let hir = regex_syntax::ParserBuilder::new()
                .utf8(false)
                .build()
                .parse(rule.regex.as_str())
                .unwrap();
            if hir.properties().maximum_len().is_some() {
                StreamingRedactor::with_patterns(&[(rule.id, rule.regex.as_str())]).unwrap();
                finite += 1;
            }
            match StreamingRedactor::with_patterns(&[(rule.id, rule.regex.as_str())]) {
                Ok(_) => supported.push(rule.id),
                Err(error) => unsupported.push(format!("{}: {error}", rule.id)),
            }
        }
        assert_eq!(rules.len(), 26);
        assert_eq!(finite, 6);
        assert_eq!(
            supported.len(),
            26,
            "supported={supported:?}, unsupported={unsupported:?}"
        );
        let patterns = rules
            .iter()
            .map(|rule| (rule.id, rule.regex.as_str()))
            .collect::<Vec<_>>();
        StreamingRedactor::with_patterns(&patterns).unwrap();
    }

    #[test]
    fn every_default_rule_has_a_positive_streaming_example_with_identical_report() {
        let patterns = super::super::DEFAULT_RULE_PATTERNS;
        let stream = StreamingRedactor::with_patterns(patterns).unwrap();
        let oracle = make_oracle(patterns);
        let examples = super::super::positive_examples();
        assert_eq!(examples.len(), patterns.len());
        for (id, input) in examples {
            let index = patterns.iter().position(|(rule, _)| *rule == id).unwrap();
            assert_ne!(
                stream.index.candidates(input.as_bytes()) & (1u64 << index),
                0,
                "candidate index must cover the positive example for {id}"
            );
            let (_, report) = oracle.redact(input.as_bytes());
            assert!(
                report.matches.iter().any(|sample| sample.rule_id == id),
                "positive fixture for {id}"
            );
            for chunk in [1, 7, BLOCK] {
                compare_prepared(&stream, &oracle, input.as_bytes(), chunk);
            }
        }
    }

    #[test]
    fn default_candidate_index_covers_every_rule_without_unbounded_dfa_allocation() {
        let patterns = super::super::DEFAULT_RULE_PATTERNS;
        let stream = StreamingRedactor::with_patterns(patterns).unwrap();
        let uncovered = patterns
            .iter()
            .enumerate()
            .filter(|(index, _)| stream.index.always & (1u64 << index) != 0)
            .map(|(_, (id, _))| *id)
            .collect::<Vec<_>>();
        assert!(
            uncovered.is_empty(),
            "rules without an indexed marker: {uncovered:?}"
        );
        assert!(stream.index.memory_usage() <= 1024 * 1024);
        assert_eq!(
            stream.index.mutation_unsafe, 0,
            "default rules need a complete placeholder/boundary proof"
        );
        assert!(stream.index.lookahead <= MAX_WIDTH + 32);
        assert_eq!(
            stream
                .index
                .candidates(b"{\"message\":\"ordinary tool output\"}\n"),
            0
        );
        let mut owned = patterns
            .iter()
            .map(|&(id, pattern)| (id, pattern.to_string()))
            .collect::<Vec<_>>();
        for index in 0..24 {
            owned.push(("bench", format!(r"\bCOURSE{index:02}_[A-Z0-9]{{32}}\b")));
        }
        let borrowed = owned
            .iter()
            .map(|(id, pattern)| (*id, pattern.as_str()))
            .collect::<Vec<_>>();
        let full = StreamingRedactor::with_patterns(&borrowed).unwrap();
        assert_eq!(
            full.index.always, 0,
            "all 50 rules must have a bounded necessary marker"
        );
        assert!(full.index.memory_usage() <= 1024 * 1024);
        assert_eq!(
            full.index.mutation_unsafe, 0,
            "all 50 benchmark rules need mutation-safe certificates"
        );
        assert_eq!(
            full.index
                .candidates(b"{\"message\":\"ordinary tool output\"}\n"),
            0
        );
    }

    #[test]
    fn clean_frame_bypass_preserves_absolute_anchors_unicode_context_and_offsets() {
        let patterns = [
            ("start", r"\AHEAD"),
            ("key", r"\bKEY[0-9]{2,8}\b"),
            ("end", r"TAIL\z"),
        ];
        let mut input = vec![b' '; 500_000];
        input.extend_from_slice(b"HEAD KEY42 TAIL");
        for chunk in [17, BLOCK, 64 * 1024] {
            compare(&patterns, &input, chunk);
        }
        let patterns = [("key", r"\bKEY[0-9]{2}\b")];
        let mut input = vec![b' '; 64 * 1024 - 1];
        input.extend_from_slice("中 KEY42 中文KEY33".as_bytes());
        compare(&patterns, &input, 7);
        let patterns = [("fold", r"(?i:k{4})")];
        let mut input = vec![b' '; 2 * 64 * 1024 - 1];
        input.extend_from_slice("KKKK".as_bytes());
        compare(&patterns, &input, BLOCK);
        let patterns = [("digits", r"\d{8,11}:[A-Za-z]{30,}")];
        let mut input = vec![b' '; 2 * 64 * 1024 - 20];
        input.extend_from_slice(format!("{}:{}", "١".repeat(11), "A".repeat(30)).as_bytes());
        compare(&patterns, &input, 13);
    }

    #[test]
    fn frame_replacements_reclassify_unsafe_rules_at_output_boundaries() {
        for later in ["REDACTED:first", "x<REDACTED", ">y", "first>y"] {
            let patterns = [("first", "SECRET"), ("second", later)];
            let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
            assert_ne!(stream.index.mutation_unsafe & 2, 0, "{later}");
            let oracle = make_oracle(&patterns);
            for offset in [
                16 * 1024 - 6,
                16 * 1024 - 1,
                16 * 1024,
                64 * 1024 - 6,
                64 * 1024 + 1,
            ] {
                let mut input = vec![b' '; offset];
                input.extend_from_slice(b"xSECRETy xSECRETy");
                compare_prepared(&stream, &oracle, &input, 31);
            }
        }
    }

    #[test]
    fn shortening_a_match_cannot_invalidate_internal_marker_distance_certificates() {
        let patterns = [("first", r"S[0-9]+"), ("second", r"(?-u:.{0,200})TAIL")];
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        assert_ne!(stream.index.mutation_unsafe & 2, 0);
        let oracle = make_oracle(&patterns);
        let mut input = b"S1 ".to_vec();
        input.resize(64 * 1024 + 100, b' ');
        input.push(b'S');
        input.extend(vec![b'1'; 15_000]);
        input.extend_from_slice(b" TAIL");
        for chunk in [7, BLOCK, 64 * 1024] {
            compare_prepared(&stream, &oracle, &input, chunk);
        }
        let patterns = [("first", "SECRET"), ("second", r"[XY].{16}\.[\w-]{3,}")];
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        assert!(stream.rules[1].linear.is_some());
        assert_ne!(
            stream.index.mutation_unsafe & 2,
            0,
            "a small bounded search head does not prove the entire prefix before an internal marker is bounded"
        );
        let oracle = make_oracle(&patterns);
        compare_prepared(&stream, &oracle, b"XSECRET.TAIL", 1);
    }

    #[test]
    fn all_fifty_active_stages_keep_priority_and_complete_within_frame_budget() {
        let owned = (0..50)
            .map(|index| format!("F{index:03}"))
            .collect::<Vec<_>>();
        let patterns = owned
            .iter()
            .map(|pattern| ("same", pattern.as_str()))
            .collect::<Vec<_>>();
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        let oracle = make_oracle(&patterns);
        let input = (owned.join(" ") + " ").repeat(1000);
        compare_prepared(&stream, &oracle, input.as_bytes(), 37);
    }

    #[test]
    fn mixed_frame_regions_preserve_ordered_results_after_expanding_and_shortening_edits() {
        let patterns = [
            ("first", r"S[0-9]+"),
            ("key", r"\bKEY[0-9]{2,8}\b"),
            ("overlap", "KEY42TAIL"),
            ("created", "REDACTED:first>KEY"),
            ("native", r"\w{2}\.[\w-]{3,}"),
            ("end", r"TAIL\z"),
        ];
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        let oracle = make_oracle(&patterns);
        let pieces = [
            b" S1KEY ".as_slice(),
            b" S12345678901234567890123456789KEY ",
            b" KEY42TAIL ",
            " 中KEY42 KEY99中文 ".as_bytes(),
            " 汉字.abc-- ١٢.xyz ".as_bytes(),
            b" KEY123456789 ",
            b" S0KEY42 TAIL ",
        ];
        let mut state = 0x7ce2_9741_u64;
        for case in 0..24 {
            let mut input = Vec::new();
            for region in 1..=5 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let offset = region * 64 * 1024 + (state as usize % 41);
                input.resize(offset - 20, b' ');
                input.extend_from_slice(pieces[(state as usize) % pieces.len()]);
            }
            input.extend_from_slice(b"TAIL");
            compare_prepared(&stream, &oracle, &input, [7, 4093, 65536][case % 3]);
        }
    }

    #[test]
    fn absolute_anchors_and_unicode_context_survive_window_rotation() {
        let patterns = [
            ("start", r"\AHEAD"),
            ("key", r"\bKEY[0-9]{2}\b"),
            ("line", r"(?m)^LINE$"),
            ("end", r"TAIL\z"),
        ];
        let mut input = b"HEAD \nLINE\n".to_vec();
        input.extend("中 KEY42 KEY42中 HEAD \nLINE\n".repeat(900).into_bytes());
        input.extend_from_slice(b"TAIL");
        for chunk in [1, 7, 127, BLOCK - 1, BLOCK, BLOCK + 1] {
            compare(&patterns, &input, chunk);
        }
    }

    #[test]
    fn skipped_placeholder_match_remains_non_overlapping() {
        let patterns = [("skip", r"<REDACTED:[A-Z]{1,20}>|SECRET")];
        let mut input = vec![b' '; BLOCK - 8];
        input.extend_from_slice(b"<REDACTED:SECRET> SECRET");
        for chunk in [1, 17, BLOCK] {
            compare(&patterns, &input, chunk);
        }
    }

    #[test]
    fn dense_finite_tokens_preserve_offsets_across_expansion_and_frame_edges() {
        let patterns = [
            ("expanding_token", r"\bKEY[A-Z]{2,5}\b"),
            ("short", r"\bLONG_[0-9]{32}\b"),
        ];
        let stream = StreamingRedactor::with_patterns(&patterns).unwrap();
        let oracle = make_oracle(&patterns);
        let mut input = vec![b' '; 64 * 1024 - 2];
        for _ in 0..1800 {
            input.extend_from_slice(
                b"KEYAB KEYABCDE KEYABCDEF LONG_01234567890123456789012345678901 ",
            );
            input.extend_from_slice("éKEYAB 。KEYAB ".as_bytes());
            input.extend_from_slice(b"\xffKEYAB\xff ");
        }
        input.extend_from_slice(b"KEYXY");
        for chunk in [1, 137, BLOCK] {
            compare_prepared(&stream, &oracle, &input, chunk);
        }
    }

    #[test]
    fn bounded_report_samples_keep_rule_priority_and_exact_counts() {
        let patterns = [("early", "EARLY"), ("late", "LATE")];
        let input = b"LATE EARLY ".repeat(2000);
        compare(&patterns, &input, 19);
        compare(&[], &input, 23);
        compare(&patterns, b"", 1);
    }

    #[test]
    fn unsupported_rules_are_rejected_instead_of_guessing_overlap() {
        for pattern in ["TOKEN.*END", "a*", "[", "a{4097}", "A(?:BC)?[A-Z]+"] {
            assert!(StreamingRedactor::with_patterns(&[("rule", pattern)]).is_err());
        }
        assert!(StreamingRedactor::with_patterns(&[("bad\nname", "a")]).is_err());
    }

    struct FailingRead;
    impl Read for FailingRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "fixture read failure",
            ))
        }
    }

    struct FailingFlush(Vec<u8>);
    impl Write for FailingFlush {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "fixture flush failure",
            ))
        }
    }

    #[test]
    fn read_and_flush_failures_never_issue_completion() {
        let stream = StreamingRedactor::with_patterns(&[("key", "SECRET")]).unwrap();
        let mut output = Vec::new();
        let error = stream.redact(FailingRead, &mut output).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(output.is_empty());
        let error = stream
            .redact(b"SECRET".as_slice(), FailingFlush(Vec::new()))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }
}

//! Redaction engine and the [`RedactedBytes`] compile-time contract.
//!
//! # Why a newtype?
//!
//! `agent_capture` writes transcript bytes into Git blobs that become part of
//! `refs/libra/traces` and (eventually) sync to R2/D1. If a future
//! refactor accidentally hands raw `&[u8]` to one of those persistence paths,
//! every still-unscanned secret in the bytes leaks into the durable store.
//! The Phase 1 risk table calls this out as P0.
//!
//! `RedactedBytes` is a transparent newtype around `Vec<u8>` that can only be
//! produced inside this module. Persistence functions take `&RedactedBytes`,
//! not `&[u8]`, so the type system enforces the redaction step at every
//! callsite. There is no public `From<Vec<u8>>` impl by design.
//!
//! # Engine
//!
//! V1 ships with a small, conservative rule set covering the common
//! high-confidence formats (AWS / GCP / GitHub / Slack / generic JWT, plus
//! a `postgres://user:pass@…` URI rule). The full `gitleaks`-style rule
//! matrix and PII detection are Phase 3 work — see
//! `docs/development/commands/_general.md` section 8.

#[doc(hidden)]
pub mod streaming;

use std::sync::Arc;

use aho_corasick::{AhoCorasick, AhoCorasickKind};
use once_cell::sync::Lazy;
use regex::bytes::Regex;
use regex_syntax::hir::{Hir, HirKind};
use serde::{Deserialize, Serialize};

/// Maximum detailed rule-hit samples retained in one redaction report.
///
/// Reports are durable diagnostics, not a transcript index.  Keeping every
/// hit lets a cap-sized adversarial transcript turn a small report into an
/// unbounded allocation and checkpoint blob.  Counts remain exact while this
/// bounded prefix provides enough detail to diagnose the rules involved.
pub const MAX_REDACTION_MATCH_SAMPLES: usize = 256;
const PREFIX_SCAN_CHUNK: usize = 64 * 1024;

/// Bytes that have passed through a [`Redactor`].
///
/// The newtype is *transparent* (the inner `Vec<u8>` is reachable via
/// [`Self::bytes`] / [`Self::into_inner`]) but not *constructible* from
/// arbitrary input — only this module can call `Self::new_unchecked`.
///
/// Persistence APIs (`observed_agents::checkpoint::write_transcript_blob`, the
/// cloud-sync transcript uploader, `HistoryManager::create_append_commit`'s
/// transcript channel) accept `&RedactedBytes` rather than `&[u8]`. Calling
/// them therefore requires going through [`Redactor::redact`] first.
///
/// # Compile-time contract
///
/// The constructor is `pub(crate)`; downstream callers cannot mint a value
/// without round-tripping through [`Redactor::redact`]. The doctest below
/// pins this — if a future refactor accidentally widens the constructor to
/// `pub`, doctest compilation succeeds and `cargo test` flips red because
/// the `compile_fail` annotation expects failure.
///
/// ```compile_fail
/// use libra_ai::observed_agents::RedactedBytes;
/// // Must NOT compile — `new_unchecked` is `pub(crate)`. If this ever
/// // builds, the contract has been silently widened and every downstream
/// // sink can be fed un-redacted bytes.
/// let _ = RedactedBytes::new_unchecked(vec![0u8]);
/// ```
///
/// ```compile_fail
/// use libra_ai::observed_agents::RedactedBytes;
/// // Must NOT compile — `data` is private.
/// let _ = RedactedBytes { data: vec![0u8] };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactedBytes {
    data: Vec<u8>,
}

impl RedactedBytes {
    /// Construct a `RedactedBytes` from already-redacted input.
    ///
    /// Visibility note: `pub(crate)` rather than `pub` so that only code
    /// inside this crate can build the type, *and* by convention only
    /// [`Redactor::redact`] (and a couple of well-named test helpers below)
    /// invokes it. External crates have no way to bypass redaction.
    pub(crate) fn new_unchecked(data: Vec<u8>) -> Self {
        Self { data }
    }

    /// Borrow the redacted byte slice.
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    /// Length of the redacted byte buffer in bytes.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// `true` if the redacted buffer is empty.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Consume the wrapper and return the inner bytes.
    pub fn into_inner(self) -> Vec<u8> {
        self.data
    }
}

impl RedactionReport {
    /// Exact number of redaction matches, including bounded samples omitted
    /// from `matches` for capacity control.
    pub fn match_count(&self) -> usize {
        self.matches.len().saturating_add(self.dropped_matches)
    }

    /// Whether the detailed match sample was truncated.
    pub fn matches_truncated(&self) -> bool {
        self.dropped_matches != 0
    }
}

impl AsRef<[u8]> for RedactedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// Single regex-based redaction rule.
#[derive(Debug, Clone)]
pub struct RedactionRule {
    pub id: &'static str,
    pub regex: Regex,
    pub replacement: &'static str,
}

/// Where a rule fired in the input.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct RedactionMatch {
    pub rule_id: String,
    pub start: usize,
    pub end: usize,
}

/// Aggregate report returned alongside [`RedactedBytes`] so callers can stamp
/// it onto `agent_session.redaction_report` and the per-checkpoint metadata
/// blob.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct RedactionReport {
    pub matches: Vec<RedactionMatch>,
    /// Number of matches omitted after [`MAX_REDACTION_MATCH_SAMPLES`].
    /// Omitted when zero to retain the existing report wire shape for normal
    /// captures.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped_matches: usize,
    pub bytes_scanned: usize,
    pub bytes_redacted: usize,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(Debug, Clone)]
enum RedactionRuleSet {
    Compiled(Arc<Vec<RedactionRule>>),
    /// A malformed built-in rule must never turn a privacy boundary into a
    /// process panic or an unredacted pass-through. The fallback replaces the
    /// whole input with a content-free placeholder until the shipped rule set
    /// is repaired.
    FailClosed,
}

const DEFAULT_RULE_INIT_FAILURE_ID: &str = "default-rule-initialization";
const DEFAULT_RULE_INIT_FAILURE_PLACEHOLDER: &[u8] = b"<REDACTED:default-rule-initialization>";

/// Redaction engine. Cheap to clone (the rules are `Arc`-shared) so the
/// runtime can keep one instance per session without paying per-rule rebuild
/// costs.
#[derive(Debug, Clone)]
pub struct Redactor {
    rules: RedactionRuleSet,
    prefilter: Option<&'static PrefixFilter>,
}

#[derive(Debug)]
struct PrefixFilter {
    matcher: AhoCorasick,
    rule_indices: Vec<usize>,
    covered: Vec<bool>,
    overlap: usize,
    absence_survives_placeholder: Vec<bool>,
    #[cfg(test)]
    scans: std::sync::atomic::AtomicUsize,
}

impl PrefixFilter {
    fn for_rules(rules: &[RedactionRule]) -> Option<Self> {
        let mut literals = Vec::new();
        let mut rule_indices = Vec::new();
        let mut covered = vec![false; rules.len()];
        let mut delimiter_bounded = vec![false; rules.len()];
        for (index, rule) in rules.iter().enumerate() {
            let Ok(hir) = regex_syntax::ParserBuilder::new()
                .utf8(false)
                .build()
                .parse(rule.regex.as_str())
            else {
                continue;
            };
            let mut prefixes = Vec::new();
            if required_start_literals(&hir, &mut prefixes) {
                covered[index] = true;
                delimiter_bounded[index] = cannot_consume_placeholder_delimiters(&hir);
                rule_indices.extend(std::iter::repeat_n(index, prefixes.len()));
                literals.extend(prefixes.into_iter().map(<[u8]>::to_vec));
            }
        }
        let overlap = literals.iter().map(Vec::len).max()?.saturating_sub(1);
        // A literal without either delimiter cannot cross a replacement's
        // boundary. For prefixes inside a placeholder, require a delimiter-
        // bounded validator and prove that it cannot match that placeholder.
        // All alternative prefixes must qualify for a rule's negative cache.
        let mut absence_survives_placeholder = covered.clone();
        for (literal, &index) in literals.iter().zip(&rule_indices) {
            if literal.contains(&b'<')
                || literal.contains(&b'>')
                || rules.iter().any(|replacement_rule| {
                    let placeholder = format!("<REDACTED:{}>", replacement_rule.id);
                    placeholder
                        .as_bytes()
                        .windows(literal.len())
                        .any(|w| w == literal)
                        && (!delimiter_bounded[index]
                            || rules[index].regex.is_match(placeholder.as_bytes()))
                })
            {
                absence_survives_placeholder[index] = false;
            }
        }
        let matcher = AhoCorasick::builder()
            .kind(Some(AhoCorasickKind::DFA))
            .build(literals)
            .ok()?;
        Some(Self {
            matcher,
            rule_indices,
            covered,
            overlap,
            absence_survives_placeholder,
            #[cfg(test)]
            scans: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn earliest_candidates(&self, input: &[u8]) -> Vec<Option<usize>> {
        #[cfg(test)]
        self.scans
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.earliest_candidates_in_chunks(input, PREFIX_SCAN_CHUNK)
    }

    fn earliest_candidates_in_chunks(&self, input: &[u8], chunk_size: usize) -> Vec<Option<usize>> {
        let mut candidates = vec![None; self.covered.len()];
        // Keep all overlapping prefixes, including identical prefixes owned
        // by different rules. A leftmost/non-overlapping search can hide one.
        for (index, chunk) in input.chunks(chunk_size).enumerate() {
            let start = index * chunk_size;
            let end = (start + chunk.len())
                .saturating_add(self.overlap)
                .min(input.len());
            for hit in self.matcher.find_overlapping_iter(&input[start..end]) {
                if hit.start() < chunk.len() {
                    let offset = start + hit.start();
                    let slot = &mut candidates[self.rule_indices[hit.pattern().as_usize()]];
                    *slot = Some(slot.map_or(offset, |old: usize| old.min(offset)));
                }
            }
        }
        candidates
    }
}

// If a regex cannot consume either delimiter, a match introduced inside a
// placeholder cannot extend into the surrounding transcript. Assertions have
// their original context because every possible match is strictly interior.
fn cannot_consume_placeholder_delimiters(hir: &Hir) -> bool {
    use regex_syntax::hir::Class;
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => true,
        HirKind::Literal(literal) => !literal.0.contains(&b'<') && !literal.0.contains(&b'>'),
        HirKind::Class(Class::Bytes(class)) => class
            .iter()
            .all(|range| b"<>".iter().all(|&c| c < range.start() || c > range.end())),
        HirKind::Class(Class::Unicode(class)) => class.iter().all(|range| {
            ['<', '>']
                .iter()
                .all(|&c| c < range.start() || c > range.end())
        }),
        HirKind::Capture(capture) => cannot_consume_placeholder_delimiters(&capture.sub),
        HirKind::Repetition(repetition) => cannot_consume_placeholder_delimiters(&repetition.sub),
        HirKind::Concat(parts) | HirKind::Alternation(parts) => {
            parts.iter().all(cannot_consume_placeholder_delimiters)
        }
    }
}

// Only certify literals starting at the first consumed byte. Unknown forms
// (including case-folded classes) keep the original regex path.
fn required_start_literals<'a>(hir: &'a Hir, literals: &mut Vec<&'a [u8]>) -> bool {
    match hir.kind() {
        HirKind::Literal(literal) if !literal.0.is_empty() => {
            literals.push(&literal.0);
            true
        }
        HirKind::Capture(capture) => required_start_literals(&capture.sub, literals),
        HirKind::Concat(parts) => parts
            .iter()
            .find(|part| !matches!(part.kind(), HirKind::Look(_) | HirKind::Empty))
            .is_some_and(|part| required_start_literals(part, literals)),
        HirKind::Alternation(parts) => parts
            .iter()
            .all(|part| required_start_literals(part, literals)),
        _ => false,
    }
}

/// Limits used only by the deadline-bound helper path.  The normal in-process
/// redactor keeps its existing behavior; the helper must fail closed instead
/// of allowing a replacement-heavy transcript to exceed its capture-memory
/// budget while it is still waiting on the parent deadline.
#[derive(Clone, Copy)]
struct RedactionLimits {
    max_output_bytes: usize,
    max_working_set_bytes: usize,
}

#[derive(Clone, Copy)]
struct RedactionLimitExceeded {
    bytes_scanned: usize,
}

/// Compute the next buffer allocation while the preceding rule pass is still
/// alive.  The bound is deliberately expressed in terms of `Vec::capacity`,
/// not its logical length: a prior matching pass may retain the full output
/// reservation even when replacements shortened the transcript.
fn bounded_next_redaction_capacity(
    limits: RedactionLimits,
    live_buffer_capacity: usize,
) -> Option<usize> {
    limits
        .max_working_set_bytes
        .checked_sub(live_buffer_capacity)
        .map(|remaining| remaining.min(limits.max_output_bytes))
        .filter(|remaining| *remaining > 0)
}

impl Redactor {
    /// Build a redactor with the v1 default rule set.
    pub fn new_default() -> Self {
        Self::with_default_prefilter(
            std::env::var_os("LIBRA_EXPERIMENTAL_REDACTION_PREFILTER")
                .is_some_and(|value| value == "1"),
        )
    }

    /// Build the default redactor with explicit control of the experimental
    /// prefix filter. The regex rules and report format are identical.
    pub fn with_default_prefilter(enabled: bool) -> Self {
        Self {
            rules: (*DEFAULT_RULES).clone(),
            prefilter: if enabled {
                DEFAULT_PREFIX_FILTER.as_ref()
            } else {
                None
            },
        }
    }

    /// Build a redactor with a caller-supplied rule set. Useful for tests.
    pub fn with_rules(rules: Vec<RedactionRule>) -> Self {
        Self {
            rules: RedactionRuleSet::Compiled(Arc::new(rules)),
            prefilter: None,
        }
    }

    /// Number of rules registered. Mostly useful for tests / diagnostics.
    pub fn rule_count(&self) -> usize {
        match &self.rules {
            RedactionRuleSet::Compiled(rules) => rules.len(),
            RedactionRuleSet::FailClosed => 0,
        }
    }

    /// Walk every rule across `input` and return the redacted bytes plus a
    /// report. Rules are applied in priority order (the order they appear in
    /// `DEFAULT_RULES`) and replacements are non-overlapping — once a span
    /// has been replaced, later rules don't re-scan the placeholder.
    pub fn redact(&self, input: &[u8]) -> (RedactedBytes, RedactionReport) {
        self.redact_owned(input.to_vec())
    }

    /// Redact an owned buffer without retaining a second full raw copy.
    ///
    /// Capture snapshots pass their bounded source buffer here directly.  At
    /// each rule boundary the old buffer is moved into the scanner and then
    /// dropped after the new redacted buffer is built, rather than cloned.
    /// This keeps the snapshot redaction working set to the current buffer,
    /// next buffer, and a bounded report — not raw + cloned buffer + next
    /// buffer for every rule.
    pub fn redact_owned(&self, output: Vec<u8>) -> (RedactedBytes, RedactionReport) {
        // `None` never imposes a limit, so the fallback is defensive only.
        // It remains fail-closed rather than panicking if this implementation
        // is ever changed to report a limit error on the ordinary path.
        self.redact_owned_limited(output, None)
            .unwrap_or_else(|error| redact_limit_fail_closed(error.bytes_scanned))
    }

    /// Redact owned bytes while bounding both the final redacted output and
    /// the two-buffer working set used by each rule pass.  `None` is a safe
    /// fail-closed result for the helper: it must not emit a frame that the
    /// parent cannot drain within the agreed memory budget.
    pub(crate) fn redact_owned_bounded(
        &self,
        output: Vec<u8>,
        max_output_bytes: usize,
        max_working_set_bytes: usize,
    ) -> Option<(RedactedBytes, RedactionReport)> {
        // Callers may hand over a logically bounded `Vec` whose allocator
        // growth left non-semantic spare capacity (for example, formatter
        // output).  There is no successor redaction buffer yet, so discard
        // that slack before establishing the two-buffer budget.  Every rule
        // pass below still accounts against the actual live `Vec::capacity`,
        // rather than treating a retained allocation as its logical length.
        let output = if output.capacity() > output.len() {
            output.into_boxed_slice().into_vec()
        } else {
            output
        };
        self.redact_owned_limited(
            output,
            Some(RedactionLimits {
                max_output_bytes,
                max_working_set_bytes,
            }),
        )
        .ok()
    }

    fn redact_owned_limited(
        &self,
        mut output: Vec<u8>,
        limits: Option<RedactionLimits>,
    ) -> Result<(RedactedBytes, RedactionReport), RedactionLimitExceeded> {
        let bytes_scanned = output.len();
        let rules = match &self.rules {
            RedactionRuleSet::Compiled(rules) => rules,
            RedactionRuleSet::FailClosed => {
                let result = redact_all_fail_closed(output);
                return if limits.is_none_or(|limits| {
                    result.0.len() <= limits.max_output_bytes
                        && result.0.len() <= limits.max_working_set_bytes
                }) {
                    Ok(result)
                } else {
                    Err(RedactionLimitExceeded { bytes_scanned })
                };
            }
        };
        let mut report = RedactionReport {
            bytes_scanned,
            ..Default::default()
        };

        // Outer None means unknown, Some(None) means proven absent. Positive
        // offsets are invalidated after edits; certified negative results can
        // survive without scanning a large transcript again.
        let mut candidates: Vec<Option<Option<usize>>> = if self.prefilter.is_some() {
            vec![None; rules.len()]
        } else {
            Vec::new()
        };
        for (index, rule) in rules.iter().enumerate() {
            // Re-scan after each rule because earlier replacements can shift
            // byte offsets. The cost is bounded — typical transcripts are
            // <16 MiB and the rule set is small.
            let buffer = output;
            let buffer_capacity = buffer.capacity();
            if limits.is_some_and(|limits| {
                buffer.len() > limits.max_output_bytes
                    || buffer.len() > limits.max_working_set_bytes
                    || buffer_capacity > limits.max_working_set_bytes
            }) {
                return Err(RedactionLimitExceeded { bytes_scanned });
            }

            // Most rules do not match a typical transcript. Avoid allocating
            // a second full-capacity buffer for those passes; besides saving
            // work, this preserves the helper's two-buffer memory bound after
            // an earlier replacement expanded the current output.
            let start = if let Some(filter) = self.prefilter.filter(|f| f.covered[index]) {
                if candidates[index].is_none() {
                    for (slot, found) in candidates
                        .iter_mut()
                        .zip(filter.earliest_candidates(&buffer))
                    {
                        *slot = Some(found);
                    }
                }
                let Some(start) = candidates[index].flatten() else {
                    output = buffer;
                    continue;
                };
                Some(start)
            } else {
                None
            };
            let mut regex_matches = rule.regex.find_iter(&buffer);
            let mut next_start = start;
            let mut hits = std::iter::from_fn(|| {
                if start.is_some() {
                    // find_at sees the original bytes before the prefix, so
                    // assertions (for example Unicode word boundaries) hold.
                    // A certified prefix also guarantees non-empty matches.
                    let hit = rule.regex.find_at(&buffer, next_start?)?;
                    next_start = Some(hit.end());
                    Some(hit)
                } else {
                    regex_matches.next()
                }
            })
            .filter(|hit| !buffer[hit.start()..hit.end()].starts_with(b"<REDACTED:"));
            let Some(first) = hits.next() else {
                output = buffer;
                continue;
            };

            let next_capacity = match limits {
                Some(limits) => bounded_next_redaction_capacity(limits, buffer_capacity)
                    .ok_or(RedactionLimitExceeded { bytes_scanned })?,
                None => buffer.len(),
            };
            let mut last_end = 0usize;
            let mut new_output = if limits.is_some() {
                let mut output = Vec::new();
                output
                    .try_reserve_exact(next_capacity)
                    .map_err(|_| RedactionLimitExceeded { bytes_scanned })?;
                // `try_reserve_exact` may legally grant more than requested.
                // Do not copy a provider transcript if that allocation would
                // exceed the two-buffer budget while `buffer` remains live.
                if output.capacity() > next_capacity {
                    return Err(RedactionLimitExceeded { bytes_scanned });
                }
                output
            } else {
                Vec::with_capacity(next_capacity)
            };
            let placeholder = format!("<REDACTED:{}>", rule.id);
            let placeholder_bytes = placeholder.as_bytes();

            for m in std::iter::once(first).chain(hits) {
                let start = m.start();
                let end = m.end();
                if !extend_redacted_with_limit(
                    &mut new_output,
                    &buffer[last_end..start],
                    limits.map(|_| next_capacity),
                ) || !extend_redacted_with_limit(
                    &mut new_output,
                    placeholder_bytes,
                    limits.map(|_| next_capacity),
                ) {
                    return Err(RedactionLimitExceeded { bytes_scanned });
                }
                if report.matches.len() < MAX_REDACTION_MATCH_SAMPLES {
                    report.matches.push(RedactionMatch {
                        rule_id: rule.id.to_string(),
                        start,
                        end,
                    });
                } else {
                    report.dropped_matches = report.dropped_matches.saturating_add(1);
                }
                report.bytes_redacted += end - start;
                last_end = end;
            }
            if !extend_redacted_with_limit(
                &mut new_output,
                &buffer[last_end..],
                limits.map(|_| next_capacity),
            ) {
                return Err(RedactionLimitExceeded { bytes_scanned });
            }
            output = new_output;
            // Replacements shift positive offsets. A negative result remains
            // valid only when no prefix can occur inside or across a generated
            // placeholder. Uncertified rules retain the full regex path.
            if let Some(filter) = self.prefilter {
                for (slot, &preserved) in candidates
                    .iter_mut()
                    .zip(&filter.absence_survives_placeholder)
                {
                    if !preserved || *slot != Some(None) {
                        *slot = None;
                    }
                }
            }
        }

        Ok((RedactedBytes::new_unchecked(output), report))
    }
}

fn extend_redacted_with_limit(output: &mut Vec<u8>, bytes: &[u8], limit: Option<usize>) -> bool {
    if let Some(limit) = limit {
        let Some(next_len) = output.len().checked_add(bytes.len()) else {
            return false;
        };
        if next_len > limit {
            return false;
        }
    }
    output.extend_from_slice(bytes);
    true
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new_default()
    }
}

/// Marker trait reserved for a future sink abstraction that persists redacted
/// bytes (e.g. a cloud-sync uploader).
///
/// NOTE (G4): the checkpoint commit writer does NOT route through this trait —
/// it enforces the same invariant directly by typing every blob parameter of
/// `history::CheckpointCommitParams` (metadata / transcript / lifecycle events
/// / redaction report) as [`RedactedBytes`], so no `&[u8]` can reach the
/// `refs/libra/traces` sink. Together with the `pub(crate)` constructor on
/// [`RedactedBytes`], nothing flows into a persistence path without first
/// passing through [`Redactor::redact`]. This trait remains an (unused)
/// placeholder so `tests/redaction_contract_test.rs` can pin the contract for
/// the day a distinct uploader sink lands.
pub trait RedactedSink {
    fn accept(&mut self, redacted: &RedactedBytes);
}

/// Default rule set. Conservative on purpose — false positives on
/// transcripts are very expensive (they make sessions unreadable) so each
/// rule below is anchored to a high-signal prefix.
static DEFAULT_PREFIX_FILTER: Lazy<Option<PrefixFilter>> = Lazy::new(|| match &*DEFAULT_RULES {
    RedactionRuleSet::Compiled(rules) => PrefixFilter::for_rules(rules),
    RedactionRuleSet::FailClosed => None,
});

mod defaults;
use defaults::DEFAULT_RULE_PATTERNS;

#[cfg(test)]
pub(crate) fn positive_examples() -> [(&'static str, String); 26] {
    let begin = "-----BEGIN RSA PRIVATE KEY-----";
    let end = "-----END RSA PRIVATE KEY-----";
    [
        ("aws-access-key-id", format!("AKIA{}", "A".repeat(16))),
        ("github-token", format!("ghp_{}", "A".repeat(36))),
        (
            "github-fine-grained-pat",
            format!("github_pat_{}", "A".repeat(20)),
        ),
        (
            "aws-secret-access-key",
            format!("aws_secret_access_key = {}", "A".repeat(40)),
        ),
        ("slack-token", format!("xoxb-{}", "a".repeat(20))),
        ("google-api-key", format!("AIza{}", "A".repeat(35))),
        ("anthropic-api-key", format!("sk-ant-{}", "A".repeat(24))),
        ("openai-api-key", format!("sk-{}", "A".repeat(24))),
        (
            "jwt",
            format!(
                "eyJ{}.{}.{}",
                "a".repeat(12),
                "b".repeat(12),
                "c".repeat(12)
            ),
        ),
        (
            "credential-uri",
            "postgres://alice:secret@db.example/app".to_string(),
        ),
        (
            "google-service-account-private-key",
            format!("\"private_key\":\"{begin}\\nbody\\n{end}\\n\""),
        ),
        ("private-key-pem", format!("{begin}\nbody\n{end}")),
        ("stripe-key", format!("sk_live_{}", "A".repeat(24))),
        ("twilio-account-sid", format!("AC{}", "a".repeat(32))),
        (
            "sendgrid-api-key",
            format!("SG.{}.{}", "a".repeat(24), "b".repeat(43)),
        ),
        ("mailgun-api-key", format!("key-{}", "a".repeat(32))),
        ("npm-token", format!("npm_{}", "A".repeat(32))),
        ("pypi-token", format!("pypi-{}", "A".repeat(32))),
        ("gitlab-pat", format!("glpat-{}", "A".repeat(24))),
        ("atlassian-api-token", format!("ATATT{}", "A".repeat(32))),
        (
            "cloudflare-bearer",
            format!("Authorization: Bearer {}", "A".repeat(40)),
        ),
        ("huggingface-token", format!("hf_{}", "A".repeat(32))),
        ("digitalocean-pat", format!("dop_v1_{}", "A".repeat(40))),
        ("telegram-bot-token", format!("12345678:{}", "A".repeat(32))),
        (
            "discord-bot-token",
            format!("{}.{}.{}", "M".repeat(24), "A".repeat(6), "a".repeat(29)),
        ),
        (
            "env-password-assignment",
            format!("password='{}'", "a".repeat(36)),
        ),
    ]
}

static DEFAULT_RULES: Lazy<RedactionRuleSet> = Lazy::new(|| {
    // A malformed future literal must fail closed rather than poison this
    // process-wide Lazy (or let raw transcript bytes reach a durable sink).
    compile_redaction_rule_set(DEFAULT_RULE_PATTERNS).unwrap_or(RedactionRuleSet::FailClosed)
});

/// Whether an identifier may appear in a durable import redaction report.
/// Import/catalog sync accepts report samples from another machine, so this
/// must be a closed vocabulary rather than merely a bounded arbitrary string:
/// otherwise a malicious report field would be a second raw-source locator
/// channel. The fail-closed placeholder is a valid durable diagnostic even
/// when the compiled default rules are unavailable.
pub(crate) fn is_durable_default_rule_id(rule_id: &str) -> bool {
    rule_id == DEFAULT_RULE_INIT_FAILURE_ID
        || matches!(
            &*DEFAULT_RULES,
            RedactionRuleSet::Compiled(rules) if rules.iter().any(|rule| rule.id == rule_id)
        )
}

fn compile_redaction_rule_set(
    raw: &[(&'static str, &'static str)],
) -> Result<RedactionRuleSet, regex::Error> {
    raw.iter()
        .map(|&(id, pattern)| {
            Regex::new(pattern).map(|regex| RedactionRule {
                id,
                regex,
                replacement: id,
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|rules| RedactionRuleSet::Compiled(Arc::new(rules)))
}

fn redact_all_fail_closed(input: Vec<u8>) -> (RedactedBytes, RedactionReport) {
    redact_limit_fail_closed(input.len())
}

fn redact_limit_fail_closed(input_len: usize) -> (RedactedBytes, RedactionReport) {
    if input_len == 0 {
        return (
            RedactedBytes::new_unchecked(Vec::new()),
            RedactionReport::default(),
        );
    }
    (
        RedactedBytes::new_unchecked(DEFAULT_RULE_INIT_FAILURE_PLACEHOLDER.to_vec()),
        RedactionReport {
            matches: vec![RedactionMatch {
                rule_id: DEFAULT_RULE_INIT_FAILURE_ID.to_string(),
                start: 0,
                end: input_len,
            }],
            dropped_matches: 0,
            bytes_scanned: input_len,
            bytes_redacted: input_len,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_prefix_can_be_rejected_by_a_delimiter_bounded_validator() {
        let rules = [
            ("first", "SECRET"),
            ("sid", "AC[0-9]{32}"),
            ("unbounded", "AC[^ ]{32}"),
        ]
        .into_iter()
        .map(|(id, pattern)| RedactionRule {
            id,
            regex: Regex::new(pattern).unwrap(),
            replacement: id,
        })
        .collect::<Vec<_>>();
        let filter = PrefixFilter::for_rules(&rules).unwrap();
        // REDACTED contains AC, but cannot contain a 32-digit suffix. The
        // negated class in the other rule could consume '>' and source bytes.
        assert!(filter.absence_survives_placeholder[1]);
        assert!(!filter.absence_survives_placeholder[2]);
    }

    #[test]
    fn proven_absence_avoids_rescanning_after_a_replacement() {
        let rules = [("first", "SECRET"), ("absent", "MISSING")]
            .into_iter()
            .map(|(id, pattern)| RedactionRule {
                id,
                regex: Regex::new(pattern).unwrap(),
                replacement: id,
            })
            .collect::<Vec<_>>();
        let filter = Box::leak(Box::new(PrefixFilter::for_rules(&rules).unwrap()));
        let fast = Redactor {
            rules: RedactionRuleSet::Compiled(Arc::new(rules.clone())),
            prefilter: Some(filter),
        };
        let legacy = Redactor::with_rules(rules);
        let input = b"SECRET ordinary output SECRET";
        assert_eq!(fast.redact(input), legacy.redact(input));
        assert_eq!(filter.scans.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn placeholder_created_prefixes_are_revalidated() {
        let secret = Regex::new("SECRET").unwrap();
        for pattern in ["REDACTED:first", "x<REDACTED", ">y", "first>y"] {
            let rules = vec![
                RedactionRule {
                    id: "first",
                    regex: secret.clone(),
                    replacement: "unused",
                },
                RedactionRule {
                    id: "probe",
                    regex: Regex::new(pattern).unwrap(),
                    replacement: "unused",
                },
            ];
            let filter = Box::leak(Box::new(PrefixFilter::for_rules(&rules).unwrap()));
            let fast = Redactor {
                rules: RedactionRuleSet::Compiled(Arc::new(rules.clone())),
                prefilter: Some(filter),
            };
            let legacy = Redactor::with_rules(rules);
            let result = fast.redact(b"xSECRETy");
            assert_eq!(result, legacy.redact(b"xSECRETy"), "{pattern}");
            assert_eq!(result.1.match_count(), 2, "must exercise a new match");
        }
    }

    #[test]
    fn cached_absence_preserves_sequential_replacement_semantics() {
        // Later rules can see text introduced by an earlier placeholder,
        // including literals spanning either delimiter. Never cache those
        // negatives, and never reuse positive offsets after a length change.
        let rules = vec![
            ("first", "SECRET"),
            ("inside", "REDACTED:first"),
            ("left", "x<REDACTED"),
            ("right", ">y"),
            ("shifted", "LATER"),
            ("absent", "NEVER_PRESENT"),
        ]
        .into_iter()
        .map(|(id, pattern)| RedactionRule {
            id,
            regex: Regex::new(pattern).unwrap(),
            replacement: id,
        })
        .collect::<Vec<_>>();
        let filter = Box::leak(Box::new(PrefixFilter::for_rules(&rules).unwrap()));
        assert!(!filter.absence_survives_placeholder[1]);
        assert!(!filter.absence_survives_placeholder[2]);
        assert!(!filter.absence_survives_placeholder[3]);
        assert!(filter.absence_survives_placeholder[5]);
        let legacy = Redactor::with_rules(rules.clone());
        let fast = Redactor {
            rules: RedactionRuleSet::Compiled(Arc::new(rules)),
            prefilter: Some(filter),
        };
        for input in [
            b"xSECRET y LATER".as_slice(),
            b"SECRET>y LATER SECRET",
            b"xSECRET LATER SECRET LATER",
            b"\xffSECRET\x00LATER\xfe",
        ] {
            assert_eq!(fast.redact(input), legacy.redact(input));
        }
    }

    #[test]
    fn absence_proof_covers_every_alternative_and_placeholder() {
        let rules = vec![
            RedactionRule {
                id: "generated",
                regex: Regex::new("SECRET").unwrap(),
                replacement: "unused",
            },
            RedactionRule {
                id: "alternatives",
                regex: Regex::new("ABSENT|generated").unwrap(),
                replacement: "unused",
            },
        ];
        let filter = Box::leak(Box::new(PrefixFilter::for_rules(&rules).unwrap()));
        assert!(!filter.absence_survives_placeholder[1]);
        let fast = Redactor {
            rules: RedactionRuleSet::Compiled(Arc::new(rules.clone())),
            prefilter: Some(filter),
        };
        let legacy = Redactor::with_rules(rules);
        assert_eq!(fast.redact(b"SECRET"), legacy.redact(b"SECRET"));
    }

    #[test]
    fn prefix_filter_preserves_priority_boundaries_and_reports() {
        let fast = Redactor::with_default_prefilter(true);
        assert!(fast.prefilter.is_some());
        let fallback = Redactor {
            rules: fast.rules.clone(),
            prefilter: None,
        };
        for input in [
            "普通开发记录",
            "前缀ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789",
            "sk-ant-abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ sk-abcdefghijklmnopqrstuvwxyz",
            "-----BEGIN PRIVATE KEY-----\nNOT A REAL KEY\n-----END PRIVATE KEY-----",
            "Authorization:\nBearer fakefakefakefakefakefakefakefakefakefake",
            "sk-xxxxx ghp_invalid 123456789:syntheticabcdefghijklmnopqrstuvwxyz",
        ] {
            assert_eq!(
                fast.redact(input.as_bytes()),
                fallback.redact(input.as_bytes())
            );
        }
        let malformed_utf8 = b"\xff ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 \xfe";
        assert_eq!(fast.redact(malformed_utf8), fallback.redact(malformed_utf8));

        let filter = fast.prefilter.unwrap();
        let text =
            "前缀 sk-ant-abcdefghijklmnopqrstuvwxyz ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let expected = filter.earliest_candidates(text.as_bytes());
        assert!(expected.iter().flatten().count() >= 2);
        for chunk_size in 1..=text.len() {
            assert_eq!(
                filter.earliest_candidates_in_chunks(text.as_bytes(), chunk_size),
                expected,
            );
        }

        let mut split = vec![b' '; PREFIX_SCAN_CHUNK - 2];
        split.extend_from_slice(b"ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789");
        let redacted = fast.redact(&split);
        assert_eq!(redacted, fallback.redact(&split));
        assert_eq!(redacted.1.match_count(), 1);
    }

    fn redact_str(redactor: &Redactor, input: &str) -> (String, RedactionReport) {
        let (bytes, report) = redactor.redact(input.as_bytes());
        (
            String::from_utf8(bytes.into_inner()).expect("UTF-8 round-trip"),
            report,
        )
    }

    #[test]
    fn redacts_aws_access_key() {
        let r = Redactor::new_default();
        let (out, report) = redact_str(&r, "AKIAIOSFODNN7EXAMPLE in transcript");
        assert!(out.contains("<REDACTED:aws-access-key-id>"));
        assert!(!out.contains("AKIAIOSFODNN7EXAMPLE"));
        assert_eq!(report.matches.len(), 1);
    }

    #[test]
    fn redacts_github_pat() {
        let r = Redactor::new_default();
        let token = "ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (out, _report) = redact_str(&r, &format!("token={token}"));
        assert!(out.contains("<REDACTED:github-token>"));
    }

    /// CEX-EntireIO Codex review P1 #7: fine-grained GitHub PATs use a
    /// distinct prefix (`github_pat_…`) and must be redacted.
    #[test]
    fn redacts_github_fine_grained_pat() {
        let r = Redactor::new_default();
        // Fine-grained PATs are quite long; 60 alphanumeric chars is well
        // within the lower bound of the live format.
        let token = format!("github_pat_{}", "x".repeat(60));
        let (out, _) = redact_str(&r, &format!("auth={token}"));
        assert!(out.contains("<REDACTED:github-fine-grained-pat>"));
        assert!(!out.contains(&token));
    }

    /// CEX-EntireIO Codex review P1 #7: AWS secret access keys.
    #[test]
    fn redacts_aws_secret_access_key_kv() {
        let r = Redactor::new_default();
        let secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let (out, _) = redact_str(
            &r,
            &format!("aws_secret_access_key = {secret}\nrest of file"),
        );
        assert!(out.contains("<REDACTED:aws-secret-access-key>"));
        assert!(!out.contains(secret));
    }

    #[test]
    fn redacts_postgres_uri() {
        let r = Redactor::new_default();
        let (out, report) = redact_str(&r, "DSN=postgres://alice:s3cret@db.example.com:5432/app");
        assert!(out.contains("<REDACTED:credential-uri>"));
        assert!(!out.contains("s3cret"));
        assert_eq!(report.matches.len(), 1);
    }

    #[test]
    fn redacts_private_key_block() {
        let r = Redactor::new_default();
        let pem = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----";
        let (out, _) = redact_str(&r, pem);
        assert_eq!(out, "<REDACTED:private-key-pem>");
    }

    #[test]
    fn passes_through_clean_text_without_modification() {
        let r = Redactor::new_default();
        let clean = "this transcript discusses Rust borrow checker and references no secrets";
        let (out, report) = redact_str(&r, clean);
        assert_eq!(out, clean);
        assert!(report.matches.is_empty());
        assert_eq!(report.bytes_redacted, 0);
        assert_eq!(report.bytes_scanned, clean.len());
    }

    /// False-positive guard: realistic non-secret developer content
    /// must pass through untouched. The positive tests confirm secrets
    /// ARE redacted; this confirms an over-broad rule doesn't corrupt a
    /// captured transcript by redacting legitimate tokens (a 40-hex git
    /// SHA, a UUID, a `path:line` ref, a semver, and prose that merely
    /// contains the words "sk"/"key"). Each string below is a plausible
    /// false-positive candidate — if a rule regex is ever loosened to
    /// match one, this test flips red.
    #[test]
    fn clean_developer_content_is_not_over_redacted() {
        let r = Redactor::new_default();
        for clean in [
            // 40-char lowercase hex git SHA — must NOT trip a rule.
            // No rule matches a bare hex run: the entropy-bearing rules
            // (aws-secret, etc.) require a `key=`/`secret=` context, and
            // the structural rules (telegram `\d{8,11}:…`, discord, jwt
            // `eyJ…`) require their own distinct shapes that 40 hex
            // chars don't satisfy.
            "commit 9f8e7d6c5b4a39281706f5e4d3c2b1a09f8e7d6c",
            // A UUID (e.g. a thread id) — hyphen-separated hex groups.
            "thread 550e8400-e29b-41d4-a716-446655440000 resumed",
            // A repo-relative path with a line number.
            "see src/internal/ai/observed_agents/redaction.rs:163",
            // A semver / version banner.
            "libra 0.17.1004 release build",
            // Prose containing the substrings "sk" and "key" without a
            // key SHAPE (no `sk-`+20chars, no `AIza`, no `xox…`).
            "the sk module exports a key helper for the task",
        ] {
            let (out, report) = redact_str(&r, clean);
            assert_eq!(out, clean, "clean content must pass through unchanged");
            assert!(
                report.matches.is_empty(),
                "clean content `{clean}` must not match any redaction rule, got {:?}",
                report.matches,
            );
        }
    }

    #[test]
    fn preserves_byte_count_metadata() {
        let r = Redactor::new_default();
        let (_, report) = redact_str(&r, "AKIAIOSFODNN7EXAMPLE");
        assert_eq!(report.bytes_scanned, "AKIAIOSFODNN7EXAMPLE".len());
        // The 20-char AKIA key gets replaced with the placeholder, but
        // bytes_redacted measures pre-replacement bytes.
        assert!(report.bytes_redacted >= 20);
    }

    /// The newtype is the contract: only this module's redact path can build
    /// a `RedactedBytes`. We exercise that path here to confirm the round-trip
    /// works and the wrapper is transparent.
    #[test]
    fn redacted_bytes_is_transparent() {
        let r = Redactor::new_default();
        let (rb, _) = r.redact(b"hello");
        assert_eq!(rb.as_ref(), b"hello");
        assert_eq!(rb.len(), 5);
        assert!(!rb.is_empty());
        assert_eq!(rb.clone().into_inner(), b"hello");
    }

    #[test]
    fn idempotent_on_already_redacted_input() {
        let r = Redactor::new_default();
        let (first, _) = r.redact(b"AKIAIOSFODNN7EXAMPLE here");
        let (second, second_report) = r.redact(first.bytes());
        assert_eq!(first, second);
        // No new matches on the placeholder.
        assert!(second_report.matches.is_empty());
    }

    #[test]
    fn owned_cap_sized_input_has_bounded_match_report() {
        // One 12-byte input unit turns into the same-size replacement. This
        // exercises the maximum snapshot source size without relying on a
        // giant diagnostic allocation: the report retains samples only.
        const TOKEN: &[u8] = b"SECRETVALUE";
        let input_limit =
            crate::internal::ai::observed_agents::TRANSCRIPT_READ_HARD_CAP_BYTES as usize;
        let units = input_limit / (TOKEN.len() + 1);
        let mut input = Vec::with_capacity(units * (TOKEN.len() + 1));
        for _ in 0..units {
            input.extend_from_slice(TOKEN);
            input.push(b' ');
        }
        let redactor = Redactor::with_rules(vec![RedactionRule {
            id: "x",
            regex: Regex::new("SECRETVALUE").expect("compile bounded test rule"),
            replacement: "x",
        }]);

        let (redacted, report) = redactor.redact_owned(input);
        assert!(
            !redacted
                .bytes()
                .windows(TOKEN.len())
                .any(|window| window == TOKEN)
        );
        assert_eq!(report.matches.len(), MAX_REDACTION_MATCH_SAMPLES);
        assert_eq!(report.dropped_matches, units - MAX_REDACTION_MATCH_SAMPLES);
        assert_eq!(report.bytes_redacted, units * TOKEN.len());
    }

    #[test]
    fn bounded_redaction_accounts_for_the_live_buffer_capacity_between_rules() {
        // A first matching rule may reserve the full redacted-output limit
        // while retaining a much shorter logical transcript. A second rule
        // must budget against that live allocation, not `buffer.len()`, or a
        // cap-sized source can transiently hold three full buffers.
        let limits = RedactionLimits {
            max_output_bytes: 24 * 1024 * 1024,
            max_working_set_bytes: 40 * 1024 * 1024,
        };
        let raw_capacity = 16 * 1024 * 1024;
        let first_capacity = bounded_next_redaction_capacity(limits, raw_capacity)
            .expect("first bounded replacement capacity");
        assert_eq!(first_capacity, limits.max_output_bytes);
        assert_eq!(
            bounded_next_redaction_capacity(limits, first_capacity),
            Some(raw_capacity),
            "the next rule receives only the capacity left after the prior live allocation"
        );
        assert!(
            first_capacity + raw_capacity <= limits.max_working_set_bytes,
            "two concurrently live redaction buffers stay within the declared budget"
        );
    }

    #[test]
    fn bounded_redaction_compacts_input_slack_before_capacity_accounting() {
        const TOKEN: &str = "TOKEN-12345678901234567890";
        let mut input = Vec::with_capacity(1024);
        input.extend_from_slice(TOKEN.as_bytes());
        assert!(
            input.capacity() > input.len(),
            "fixture must carry allocator slack that is not transcript content"
        );
        let raw_bytes = input.len();
        let redactor = Redactor::with_rules(vec![RedactionRule {
            id: "token",
            regex: Regex::new(TOKEN).expect("compile bounded test rule"),
            replacement: "x",
        }]);

        let (redacted, report) = redactor
            .redact_owned_bounded(input, raw_bytes * 2, raw_bytes * 5 / 2)
            .expect("allocator slack alone must not make a bounded source partial");
        assert_eq!(report.match_count(), 1);
        assert_eq!(redacted.bytes(), b"<REDACTED:token>");
    }

    #[test]
    fn bounded_redaction_keeps_two_matching_rule_passes_within_the_allocation_budget() {
        // Keep each replacement the same width as its token so this exercises
        // allocation accounting rather than output-growth rejection.
        let mut input = Vec::with_capacity(128);
        input.resize(128, b'x');
        input[..12].copy_from_slice(b"FIRST_TOKEN1");
        input[64..76].copy_from_slice(b"SECOND_TOKEN");
        let raw_capacity = input.capacity();
        let output_cap = raw_capacity * 2;
        let working_set_cap = raw_capacity + output_cap;
        let redactor = Redactor::with_rules(vec![
            RedactionRule {
                id: "a",
                regex: Regex::new("FIRST_TOKEN1").expect("compile first bounded rule"),
                replacement: "a",
            },
            RedactionRule {
                id: "b",
                regex: Regex::new("SECOND_TOKEN").expect("compile second bounded rule"),
                replacement: "b",
            },
        ]);

        let (redacted, report) = redactor
            .redact_owned_bounded(input, output_cap, working_set_cap)
            .expect("same-width bounded redaction should succeed");
        assert_eq!(report.match_count(), 2);
        let output = redacted.into_inner();
        assert!(
            output.capacity() <= raw_capacity,
            "the second matching pass may reserve only the budget left after the first output buffer"
        );
        assert!(
            output
                .windows("FIRST_TOKEN1".len())
                .all(|window| window != b"FIRST_TOKEN1")
                && output
                    .windows("SECOND_TOKEN".len())
                    .all(|window| window != b"SECOND_TOKEN"),
            "both matching tokens must be redacted"
        );
    }

    #[test]
    fn applies_multiple_rules_in_one_pass() {
        let r = Redactor::new_default();
        let input = "ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa AKIAIOSFODNN7EXAMPLE";
        let (out, report) = redact_str(&r, input);
        assert!(out.contains("<REDACTED:github-token>"));
        assert!(out.contains("<REDACTED:aws-access-key-id>"));
        assert_eq!(report.matches.len(), 2);
    }

    // ── Phase 3.2 expanded rules ─────────────────────────────────────────

    #[test]
    fn redacts_anthropic_api_key_with_correct_tag() {
        // Anthropic keys share the `sk-` prefix with OpenAI keys, so the
        // more-specific `sk-ant-…` rule must fire first to give the right
        // provider tag. If this regresses (rule order swapped or the
        // `anthropic-api-key` rule is removed), the placeholder would be
        // `<REDACTED:openai-api-key>` and downstream provenance would lose
        // the Anthropic attribution.
        let r = Redactor::new_default();
        let key = format!("sk-ant-{}", "a".repeat(40));
        let (out, report) = redact_str(&r, &format!("ANTHROPIC_API_KEY={key}"));
        assert!(out.contains("<REDACTED:anthropic-api-key>"));
        assert!(!out.contains("<REDACTED:openai-api-key>"));
        assert!(!out.contains(&key));
        assert!(
            report
                .matches
                .iter()
                .any(|m| m.rule_id == "anthropic-api-key")
        );
    }

    #[test]
    fn redacts_stripe_secret_key() {
        let r = Redactor::new_default();
        // Composed at runtime to dodge GitHub's secret-scanning push
        // protection — the literal `sk_live_<24+ alphanumeric>` shape
        // is flagged by Stripe's pattern even when the value is fake.
        let key = format!("sk_live_{}", "a".repeat(24));
        let (out, _) = redact_str(&r, &format!("STRIPE={key}"));
        assert!(out.contains("<REDACTED:stripe-key>"));
        assert!(!out.contains(&key));
    }

    #[test]
    fn redacts_stripe_test_key() {
        let r = Redactor::new_default();
        let key = format!("sk_test_{}", "b".repeat(24));
        let (out, _) = redact_str(&r, &key);
        assert!(out.contains("<REDACTED:stripe-key>"));
    }

    #[test]
    fn redacts_twilio_account_sid() {
        let r = Redactor::new_default();
        // Fixture is composed at runtime so the literal `AC<32 hex>`
        // string never appears in source — GitHub's secret-scanning push
        // protection flags both AC- and SK-prefixed Twilio shapes
        // verbatim regardless of whether the digits are real.
        let sid = format!("AC{}", "0123456789abcdef".repeat(2));
        let (out, _) = redact_str(&r, &format!("twilio={sid}"));
        assert!(out.contains("<REDACTED:twilio-account-sid>"));
        assert!(!out.contains(&sid));
    }

    #[test]
    fn redacts_sendgrid_key() {
        let r = Redactor::new_default();
        let key = "SG.aaaaaaaaaaaaaaaaaaaaaa.bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let (out, _) = redact_str(&r, key);
        assert!(out.contains("<REDACTED:sendgrid-api-key>"));
    }

    #[test]
    fn redacts_npm_token() {
        let r = Redactor::new_default();
        let token = "npm_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (out, _) = redact_str(&r, &format!("NPM_TOKEN={token}"));
        assert!(out.contains("<REDACTED:npm-token>"));
    }

    #[test]
    fn redacts_gitlab_pat() {
        let r = Redactor::new_default();
        let token = "glpat-aaaaaaaaaaaaaaaaaaaa";
        let (out, _) = redact_str(&r, &format!("GITLAB_TOKEN={token}"));
        assert!(out.contains("<REDACTED:gitlab-pat>"));
    }

    #[test]
    fn redacts_huggingface_token() {
        let r = Redactor::new_default();
        let token = "hf_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (out, _) = redact_str(&r, token);
        assert!(out.contains("<REDACTED:huggingface-token>"));
    }

    #[test]
    fn redacts_digitalocean_pat() {
        let r = Redactor::new_default();
        let token = "dop_v1_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (out, _) = redact_str(&r, token);
        assert!(out.contains("<REDACTED:digitalocean-pat>"));
    }

    #[test]
    fn redacts_env_password_assignment() {
        let r = Redactor::new_default();
        // Value is 36 chars, above the 32-char floor.
        let secret = "correcthorsebatterystaple_42abcdefAB";
        assert!(secret.len() >= 32);
        let (out, _) = redact_str(&r, &format!("DB_PASSWORD={secret}"));
        assert!(out.contains("<REDACTED:env-password-assignment>"));
        assert!(!out.contains(secret));
    }

    /// Regression for the Phase 3 threshold tightening: a benign 16-char
    /// value next to a `password=` keyword must NOT be redacted under the
    /// new {32,} lower bound. This is the false-positive class Codex
    /// flagged.
    #[test]
    fn does_not_redact_short_env_password_values() {
        let r = Redactor::new_default();
        let benign = "password=changeme12345678";
        assert_eq!(benign.len() - "password=".len(), 16);
        let (out, _) = redact_str(&r, benign);
        assert!(
            !out.contains("<REDACTED:env-password-assignment>"),
            "expected benign 16-char value to round-trip; got {out}"
        );
    }

    #[test]
    fn redacts_atlassian_api_token() {
        let r = Redactor::new_default();
        let token = "ATATT3xFfGF0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (out, _) = redact_str(&r, token);
        assert!(out.contains("<REDACTED:atlassian-api-token>"));
    }

    #[test]
    fn redacts_pypi_token() {
        let r = Redactor::new_default();
        let token = "pypi-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (out, _) = redact_str(&r, token);
        assert!(out.contains("<REDACTED:pypi-token>"));
    }

    #[test]
    fn redacts_mailgun_api_key() {
        let r = Redactor::new_default();
        // Composed at runtime so the literal `key-<32 hex>` shape never
        // appears in source — same reason as the Twilio fixture.
        let key = format!("key-{}", "0123456789abcdef".repeat(2));
        let (out, _) = redact_str(&r, &format!("MAILGUN={key}"));
        assert!(out.contains("<REDACTED:mailgun-api-key>"));
        assert!(!out.contains(&key));
    }

    #[test]
    fn redacts_cloudflare_bearer() {
        let r = Redactor::new_default();
        // 40 alphanumeric chars after `Bearer ` is the documented shape.
        let token = "abcdefghijklmnopqrstuvwxyz0123456789ABCD";
        assert_eq!(token.len(), 40);
        let header = format!("Authorization: Bearer {token}\n");
        let (out, _) = redact_str(&r, &header);
        assert!(out.contains("<REDACTED:cloudflare-bearer>"));
        assert!(!out.contains(token));
    }

    #[test]
    fn redacts_google_service_account_private_key() {
        let r = Redactor::new_default();
        // Compose the JSON at runtime so the literal PKCS#8 prefix (which
        // some secret scanners use as a heuristic) never appears in
        // source. The fixture body is just `xxxx…` — enough to satisfy
        // the regex's `[\s\S]*?` between the BEGIN/END markers.
        let body = "x".repeat(40);
        let begin = "-----BEGIN PRIVATE KEY-----";
        let end = "-----END PRIVATE KEY-----";
        let json = format!(
            r#"{{"type":"service_account","private_key":"{begin}\n{body}\n{end}\n","client_email":"x@y.iam.gserviceaccount.com"}}"#
        );
        let (out, _) = redact_str(&r, &json);
        assert!(
            out.contains("<REDACTED:google-service-account-private-key>"),
            "expected service-account redaction; got {out}"
        );
        assert!(!out.contains(&body));
        // The non-private-key fields stay around — only the key itself is
        // collapsed to the placeholder.
        assert!(out.contains("\"type\":\"service_account\""));
        assert!(out.contains("\"client_email\""));
    }

    #[test]
    fn json_private_key_redaction_keeps_record_boundaries_and_escaped_quotes() {
        let redactor = Redactor::new_default();
        let begin = "-----BEGIN RSA PRIVATE KEY-----";
        let end = "-----END RSA PRIVATE KEY-----";
        let field = format!(r#""private_key":"{begin}body \"quoted\" tail{end}""#);
        let input = format!("{{{field},\"ordinary\":1}}\n{{{field},\"ordinary\":2}}");
        let (output, report) = redactor.redact(input.as_bytes());
        let text = String::from_utf8(output.into_inner()).unwrap();
        assert_eq!(report.match_count(), 2);
        assert!(
            report
                .matches
                .iter()
                .all(|sample| sample.rule_id == "google-service-account-private-key")
        );
        assert_eq!(report.matches[0].end, 1 + field.len());
        assert!(text.contains("\"ordinary\":1"));
        assert!(text.contains("\"ordinary\":2"));
        assert!(!text.contains("body"));
    }

    #[test]
    fn redacts_telegram_bot_token() {
        let r = Redactor::new_default();
        let token = "1234567890:AAEhBP0av28aaaaaaaaaaaaaaaaaaaaaaaa";
        let (out, _) = redact_str(&r, &format!("https://api.telegram.org/bot{token}/getMe"));
        assert!(out.contains("<REDACTED:telegram-bot-token>"));
        assert!(!out.contains(token));
    }

    /// Slack tokens (`xox[abprs]-…`) must be redacted before an observed
    /// transcript is persisted. The fixture is composed at runtime so a
    /// literal Slack-token shape isn't checked into source (GitHub
    /// secret-scanning push protection flags the literal shape even for
    /// fake values).
    #[test]
    fn redacts_slack_token() {
        let r = Redactor::new_default();
        let token = format!("xoxb-{}", "a".repeat(24));
        let (out, report) = redact_str(&r, &format!("SLACK_TOKEN={token}"));
        assert!(out.contains("<REDACTED:slack-token>"));
        assert!(!out.contains(&token));
        assert!(report.matches.iter().any(|m| m.rule_id == "slack-token"));
    }

    /// Google API keys (`AIza` + 35 chars) must be redacted. Composed at
    /// runtime to dodge secret-scanning push protection.
    #[test]
    fn redacts_google_api_key() {
        let r = Redactor::new_default();
        let key = format!("AIza{}", "a".repeat(35));
        let (out, report) = redact_str(&r, &format!("GOOGLE_API_KEY={key}"));
        assert!(out.contains("<REDACTED:google-api-key>"));
        assert!(!out.contains(&key));
        assert!(report.matches.iter().any(|m| m.rule_id == "google-api-key"));
    }

    /// OpenAI keys (`sk-…`, distinct from the more-specific `sk-ant-…`
    /// Anthropic shape) must be redacted and tagged `openai-api-key`.
    /// The fixture deliberately does NOT start with `ant-` so the
    /// Anthropic rule does not claim it.
    ///
    /// `redacts_anthropic_api_key_with_correct_tag` already asserts the
    /// *negative* (an `sk-ant-…` key must NOT get the `openai-api-key`
    /// tag); this is the missing *positive* counterpart — a plain
    /// `sk-…` key actually gets redacted and tagged `openai-api-key`.
    #[test]
    fn redacts_openai_api_key() {
        let r = Redactor::new_default();
        let key = format!("sk-{}", "a".repeat(24));
        let (out, report) = redact_str(&r, &format!("OPENAI_API_KEY={key}"));
        assert!(out.contains("<REDACTED:openai-api-key>"));
        assert!(!out.contains("<REDACTED:anthropic-api-key>"));
        assert!(!out.contains(&key));
        assert!(report.matches.iter().any(|m| m.rule_id == "openai-api-key"));
    }

    /// JWTs (`eyJ…header.payload.signature`) must be redacted — they
    /// frequently carry bearer credentials. Composed from three
    /// base64url-shaped segments at runtime.
    #[test]
    fn redacts_jwt() {
        let r = Redactor::new_default();
        let jwt = format!(
            "eyJ{}.{}.{}",
            "a".repeat(12),
            "b".repeat(12),
            "c".repeat(12)
        );
        let (out, report) = redact_str(&r, &format!("Authorization: Bearer {jwt}"));
        assert!(out.contains("<REDACTED:jwt>"));
        assert!(!out.contains(&jwt));
        assert!(report.matches.iter().any(|m| m.rule_id == "jwt"));
    }

    #[test]
    fn redacts_discord_bot_token() {
        let r = Redactor::new_default();
        // Synthesised fixture matching the documented Discord token shape
        // (`<24-char-base64>.<6-char>.<27+-char>`) without checking in a
        // single literal string that GitHub's secret-scanning push
        // protection would flag as a "Discord Bot Token" regardless of
        // whether it's actually live. Splitting the parts and joining at
        // runtime keeps the test deterministic without tripping the
        // scanner.
        let part1 = "M".repeat(24);
        let part2 = "GabcDe";
        let part3 = "a".repeat(29);
        let token = format!("{part1}.{part2}.{part3}");
        let (out, _) = redact_str(&r, &token);
        assert!(out.contains("<REDACTED:discord-bot-token>"));
        assert!(!out.contains(&token));
    }

    /// Regression: the new rules should not fire on benign nearby text. A
    /// short clean transcript with no secret-like patterns must round-trip
    /// untouched.
    #[test]
    fn expanded_rules_do_not_fire_on_benign_text() {
        let r = Redactor::new_default();
        let benign = "the quick brown fox jumps over the lazy dog and eats kibble";
        let (out, report) = redact_str(&r, benign);
        assert_eq!(out, benign);
        assert!(report.matches.is_empty());
    }

    /// The shipped default rule set must compile to the normal selective
    /// redactor rather than the fail-closed fallback.
    #[test]
    fn default_rules_initialize_to_compiled_rule_set() {
        let r = Redactor::new_default();
        assert!(
            r.rule_count() >= 8,
            "default redactor must register at least the v1 rule set; got {}",
            r.rule_count()
        );
    }

    /// A malformed future built-in regex must not panic or poison the global
    /// initializer. It must redact the complete payload, because silently
    /// skipping a broken secret rule would weaken the durable privacy gate.
    #[test]
    fn malformed_default_rule_fails_closed_without_exposing_input() {
        // A valid rule before the malformed future rule must not leave a
        // partially compiled, selectively-redacting set in service.
        let rules =
            compile_redaction_rule_set(&[("valid", r"harmless"), ("invalid", r"(?=unsupported)")])
                .unwrap_or(RedactionRuleSet::FailClosed);
        assert!(matches!(rules, RedactionRuleSet::FailClosed));
        let redactor = Redactor {
            rules,
            prefilter: None,
        };
        let secret = "harmless never-persist-this-secret";
        let (output, report) = redact_str(&redactor, secret);

        assert_eq!(output, "<REDACTED:default-rule-initialization>");
        assert!(!output.contains(secret));
        assert_eq!(report.bytes_scanned, secret.len());
        assert_eq!(report.bytes_redacted, secret.len());
        assert_eq!(report.matches.len(), 1);
        assert_eq!(report.matches[0].rule_id, DEFAULT_RULE_INIT_FAILURE_ID);
        assert_eq!(report.matches[0].start, 0);
        assert_eq!(report.matches[0].end, secret.len());
    }
}

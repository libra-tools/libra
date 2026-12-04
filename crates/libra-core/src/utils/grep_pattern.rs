//! Shared `--grep` pattern handling for `log`, `rev-list`, and `grep` (ADR-LG-02, ADR-LG-09).
//!
//! Git's default commit-message grep is POSIX basic regex, not a plain
//! substring and not Rust regex syntax. This module owns dialect resolution,
//! BRE/ERE/Perl compilation, runtime matching, and the "only message body"
//! scope so commands share one implementation.

use crate::utils::error::{CliError, CliResult, StableErrorCode};

/// Default limit for backtracking steps in the Perl (`fancy-regex`) engine.
pub const DEFAULT_BACKTRACK_LIMIT: usize = 250_000;

/// Maximum allowed pattern length in bytes.
pub const MAX_PATTERN_LEN: usize = 32 * 1024;

/// The `--grep` pattern dialect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrepPatternType {
    /// POSIX basic regex (Git's default; GNU `\+`, `\?`, `\|` extensions).
    Basic,
    /// POSIX extended regex.
    Extended,
    /// Literal byte string.
    Fixed,
    /// Perl-compatible regex (`fancy-regex`).
    Perl,
}

impl GrepPatternType {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "basic" => Some(Self::Basic),
            "extended" => Some(Self::Extended),
            "fixed" => Some(Self::Fixed),
            "perl" => Some(Self::Perl),
            _ => None,
        }
    }

    pub fn as_config_value(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Extended => "extended",
            Self::Fixed => "fixed",
            Self::Perl => "perl",
        }
    }
}

/// A compiled matcher wrapping either a linear DFA (`regex::Regex`) or a
/// backtracking Perl engine (`fancy_regex::Regex`).
#[derive(Clone, Debug)]
pub struct GrepMatcher {
    pattern: String,
    inner: MatcherInner,
}

#[derive(Clone, Debug)]
enum MatcherInner {
    Linear(regex::Regex),
    Perl(fancy_regex::Regex),
}

impl GrepMatcher {
    /// The original pattern string before dialect translation.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// Check if `text` matches this pattern.
    pub fn is_match(&self, text: &str) -> CliResult<bool> {
        match &self.inner {
            MatcherInner::Linear(re) => Ok(re.is_match(text)),
            MatcherInner::Perl(re) => re.is_match(text).map_err(|err| {
                CliError::fatal(format!(
                    "regex execution failed for pattern '{}': {err}",
                    self.pattern
                ))
                .with_stable_code(StableErrorCode::InternalInvariant)
            }),
        }
    }

    /// Find the first match span `(start, end)` in `text`.
    pub fn find(&self, text: &str) -> CliResult<Option<(usize, usize)>> {
        match &self.inner {
            MatcherInner::Linear(re) => Ok(re.find(text).map(|m| (m.start(), m.end()))),
            MatcherInner::Perl(re) => match re.find(text) {
                Ok(Some(m)) => Ok(Some((m.start(), m.end()))),
                Ok(None) => Ok(None),
                Err(err) => Err(CliError::fatal(format!(
                    "regex execution failed for pattern '{}': {err}",
                    self.pattern
                ))
                .with_stable_code(StableErrorCode::InternalInvariant)),
            },
        }
    }

    /// Find all non-overlapping match spans `(start, end)` in `text`.
    pub fn find_all(&self, text: &str) -> CliResult<Vec<(usize, usize)>> {
        match &self.inner {
            MatcherInner::Linear(re) => {
                Ok(re.find_iter(text).map(|m| (m.start(), m.end())).collect())
            }
            MatcherInner::Perl(re) => {
                let mut spans = Vec::new();
                for item in re.find_iter(text) {
                    match item {
                        Ok(m) => spans.push((m.start(), m.end())),
                        Err(err) => {
                            return Err(CliError::fatal(format!(
                                "regex execution failed for pattern '{}': {err}",
                                self.pattern
                            ))
                            .with_stable_code(StableErrorCode::InternalInvariant));
                        }
                    }
                }
                Ok(spans)
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn from_regex(re: regex::Regex) -> Self {
        Self {
            pattern: re.as_str().to_string(),
            inner: MatcherInner::Linear(re),
        }
    }
}

/// Translate the body of a POSIX BRE/ERE bracket expression (`[...]`) into
/// syntax accepted by Rust's `regex` crate.
///
/// In POSIX BRE and ERE, backslash (`\`) is a literal character inside `[...]`
/// (never an escape sequence, so `[\d]` is the 2-character set `{\, d}`, not
/// PCRE digits), a leading `]` immediately after `[` or `[^` is a literal `]`,
/// and POSIX classes such as `[:digit:]` are preserved verbatim. Rust's `regex`
/// crate treats `\`, nested `[`, and doubled `--`/`&&`/`~~` specially inside
/// character classes, so this helper escapes them to match POSIX semantics.
fn escape_posix_bracket_body(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    out: &mut String,
) {
    if chars.next_if_eq(&'^').is_some() {
        out.push('^');
    }
    if chars.next_if_eq(&']').is_some() {
        out.push_str(r"\]");
    }
    while let Some(ch) = chars.next() {
        match ch {
            ']' => {
                out.push(']');
                return;
            }
            '\\' => {
                out.push_str(r"\\");
            }
            '[' => {
                if let Some(&marker @ (':' | '.' | '=')) = chars.peek() {
                    out.push('[');
                    out.push(marker);
                    let _ = chars.next();
                    while let Some(inner) = chars.next() {
                        out.push(inner);
                        if inner == marker && chars.next_if_eq(&']').is_some() {
                            out.push(']');
                            break;
                        }
                    }
                } else {
                    out.push_str(r"\[");
                }
            }
            '-' if chars.peek() == Some(&'-') => {
                out.push_str(r"\-");
            }
            '&' if chars.peek() == Some(&'&') => {
                out.push_str(r"\&");
            }
            '~' if chars.peek() == Some(&'~') => {
                out.push_str(r"\~");
            }
            other => out.push(other),
        }
    }
}

/// Translate POSIX extended regex to Rust `regex` syntax by preserving POSIX
/// bracket expression rules (notably literal `\` inside `[...]`, so `[\d]` and
/// `[\w]` are character sets rather than PCRE shorthand classes).
pub fn posix_ere_to_rust_regex(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                out.push('\\');
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            }
            '[' => {
                out.push('[');
                escape_posix_bracket_body(&mut chars, &mut out);
            }
            other => out.push(other),
        }
    }
    out
}

/// Translate POSIX basic regex to the extended dialect the `regex` crate
/// speaks: unescaped ERE operators outside bracket expressions become escaped
/// literals, the BRE escaped forms (`\(`, `\+`, …) become their ERE operators,
/// and POSIX bracket expressions (`[...]`) treat `\` as a literal character.
pub fn bre_to_ere(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some(next @ ('(' | ')' | '{' | '}' | '+' | '?' | '|')) => out.push(next),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            },
            '[' => {
                out.push('[');
                escape_posix_bracket_body(&mut chars, &mut out);
            }
            '(' | ')' | '{' | '}' | '+' | '?' | '|' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

/// Resolve the effective dialect: an explicit CLI selector wins; otherwise
/// `grep.patternType`, then `grep.extendedRegexp`, then Git's default (basic).
pub fn resolve_pattern_type(
    cli: Option<GrepPatternType>,
    config_pattern_type: Option<&str>,
    config_extended_regexp: Option<bool>,
) -> GrepPatternType {
    if let Some(cli) = cli {
        return cli;
    }
    if let Some(raw) = config_pattern_type
        && let Some(parsed) = GrepPatternType::parse(raw)
    {
        return parsed;
    }
    if config_extended_regexp == Some(true) {
        GrepPatternType::Extended
    } else {
        GrepPatternType::Basic
    }
}

/// Check if a Perl regex contains constructs not supported by fancy-regex
/// (ADR-LG-09).
fn check_unsupported_pcre_syntax(pattern: &str) -> Option<&'static str> {
    let bytes = pattern.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut in_class = false;
    let mut in_quote = false;
    // Track extended-mode (`(?x)`) scope across parentheses so `# ...\n`
    // comments active under `(?x)` / `(?x:...)` are skipped without leaking
    // past the enclosing group or `(?-x)`.
    let mut current_x = false;
    let mut x_stack: Vec<bool> = Vec::new();

    while i < len {
        if in_quote {
            if bytes[i] == b'\\' && i + 1 < len && bytes[i + 1] == b'E' {
                in_quote = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        if bytes[i] == b'\\' {
            if i + 1 < len {
                let next = bytes[i + 1];
                if next == b'Q' {
                    in_quote = true;
                } else if !in_class && next == b'K' {
                    // 1. Unescaped `\K` outside character classes and `\Q...\E`.
                    return Some(r"\K");
                }
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        if in_class {
            if bytes[i] == b'[' && i + 1 < len && matches!(bytes[i + 1], b':' | b'.' | b'=') {
                let delim = bytes[i + 1];
                let mut j = i + 2;
                let mut closed_at = None;
                while j + 1 < len {
                    if bytes[j] == delim && bytes[j + 1] == b']' {
                        closed_at = Some(j + 2);
                        break;
                    }
                    j += 1;
                }
                if let Some(next_i) = closed_at {
                    i = next_i;
                    continue;
                }
            }
            if bytes[i] == b']' {
                in_class = false;
            }
            i += 1;
            continue;
        }

        if current_x && bytes[i] == b'#' {
            // Extended-mode line comment `# ...\n` runs until newline or EOF.
            match bytes[i + 1..].iter().position(|&b| b == b'\n') {
                Some(nl_rel) => i = i + 1 + nl_rel + 1,
                None => break,
            }
            continue;
        }

        if bytes[i] == b'[' {
            in_class = true;
            i += 1;
            // Leading `^` negates the class; a `]` immediately after `[` or `[^`
            // is a literal class member rather than closing the class.
            if i < len && bytes[i] == b'^' {
                i += 1;
            }
            if i < len && bytes[i] == b']' {
                i += 1;
            }
            continue;
        }

        if bytes[i] == b')' {
            if let Some(prev_x) = x_stack.pop() {
                current_x = prev_x;
            }
            i += 1;
            continue;
        }

        if bytes[i] == b'(' {
            if i + 1 < len {
                match bytes[i + 1] {
                    // 2. `(*VERB)` constructs outside escapes, comments, and
                    //    character classes, e.g. `(*FAIL)`, `(*ACCEPT)`, `(*SKIP)`.
                    b'*' => return Some("(*VERB)"),
                    b'?' => {
                        let rest = &bytes[i + 2..];
                        if rest.starts_with(b"#") {
                            // PCRE inline comment `(?#...)` ends at the first `)`.
                            if let Some(close_rel) = rest[1..].iter().position(|&b| b == b')') {
                                i = i + 3 + close_rel + 1;
                                continue;
                            }
                            break;
                        }
                        // 3. PCRE recursion / subroutine calls: `(?R)`, `(?0)`, `(?1)`,
                        //    `(?+1)`, `(?-1)`, `(?P>name)`, `(?&name)`.
                        //    Supported Python-style named captures `(?P<name>...)` and
                        //    backreferences `(?P=name)` remain allowed.
                        let is_recursion = rest.starts_with(b"R")
                            || rest.starts_with(b"P>")
                            || rest.starts_with(b"&")
                            || rest.first().is_some_and(u8::is_ascii_digit)
                            || matches!(rest, [b'+' | b'-', b'0'..=b'9', ..]);
                        if is_recursion {
                            return Some("recursion");
                        }

                        // Parse inline / scoped flag groups such as `(?x)`,
                        // `(?-x)`, `(?x:...)`, `(?ix-m:...)` to track `x` scope.
                        let mut j = i + 2;
                        let mut neg = false;
                        let mut next_x = current_x;
                        let mut saw_flag = false;
                        let mut valid_flags = true;
                        let mut flag_term = None;
                        while j < len {
                            let b = bytes[j];
                            if current_x && matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                                j += 1;
                                continue;
                            }
                            match b {
                                b'i' | b'm' | b's' | b'U' | b'u' => {
                                    saw_flag = true;
                                    j += 1;
                                }
                                b'x' => {
                                    saw_flag = true;
                                    next_x = !neg;
                                    j += 1;
                                }
                                b'-' if !neg => {
                                    neg = true;
                                    j += 1;
                                }
                                b')' if saw_flag => {
                                    flag_term = Some((b')', j + 1));
                                    break;
                                }
                                b':' => {
                                    flag_term = Some((b':', j + 1));
                                    break;
                                }
                                _ => {
                                    valid_flags = false;
                                    break;
                                }
                            }
                        }

                        if valid_flags && let Some((term, next_i)) = flag_term {
                            if term == b')' {
                                current_x = next_x;
                            } else {
                                x_stack.push(current_x);
                                current_x = next_x;
                            }
                            i = next_i;
                            continue;
                        }

                        x_stack.push(current_x);
                        i += 2;
                        continue;
                    }
                    _ => {}
                }
            }
            x_stack.push(current_x);
            i += 1;
            continue;
        }

        i += 1;
    }

    None
}

/// Compile pattern operands with shared dialect rules and word boundary option.
pub fn compile_grep_patterns_with_options(
    patterns: &[String],
    kind: GrepPatternType,
    ignore_case: bool,
    word_regexp: bool,
) -> CliResult<Vec<GrepMatcher>> {
    patterns
        .iter()
        .map(|pattern| {
            if pattern.len() > MAX_PATTERN_LEN {
                return Err(CliError::fatal(format!(
                    "invalid pattern '{pattern}': pattern exceeds maximum supported length ({MAX_PATTERN_LEN} bytes)"
                ))
                .with_exit_code(129)
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }

            match kind {
                GrepPatternType::Perl => {
                    if let Some(feature) = check_unsupported_pcre_syntax(pattern) {
                        return Err(CliError::fatal(format!(
                            "PCRE feature '{feature}' is not supported in this build: '{pattern}'"
                        ))
                        .with_exit_code(129)
                        .with_stable_code(StableErrorCode::CliInvalidArguments));
                    }

                    let pattern_str = if word_regexp {
                        format!(r"\b(?:{pattern})\b")
                    } else {
                        pattern.clone()
                    };

                    let mut builder = fancy_regex::RegexBuilder::new(&pattern_str);
                    builder
                        .case_insensitive(ignore_case)
                        .backtrack_limit(DEFAULT_BACKTRACK_LIMIT);
                    let re = builder.build().map_err(|error| {
                        CliError::fatal(format!("invalid --grep pattern '{pattern}': {error}"))
                            .with_exit_code(129)
                            .with_stable_code(StableErrorCode::CliInvalidArguments)
                    })?;
                    Ok(GrepMatcher {
                        pattern: pattern.clone(),
                        inner: MatcherInner::Perl(re),
                    })
                }
                _ => {
                    let mut translated = match kind {
                        GrepPatternType::Fixed => regex::escape(pattern),
                        GrepPatternType::Extended => posix_ere_to_rust_regex(pattern),
                        GrepPatternType::Basic => bre_to_ere(pattern),
                        GrepPatternType::Perl => unreachable!(),
                    };
                    if word_regexp {
                        translated = format!(r"\b(?:{translated})\b");
                    }
                    let re = regex::RegexBuilder::new(&translated)
                        .case_insensitive(ignore_case)
                        .build()
                        .map_err(|error| {
                            CliError::fatal(format!("invalid --grep pattern '{pattern}': {error}"))
                                .with_exit_code(129)
                                .with_stable_code(StableErrorCode::CliInvalidArguments)
                        })?;
                    Ok(GrepMatcher {
                        pattern: pattern.clone(),
                        inner: MatcherInner::Linear(re),
                    })
                }
            }
        })
        .collect()
}

/// Compile pattern operands with shared dialect rules.
pub fn compile_grep_patterns(
    patterns: &[String],
    kind: GrepPatternType,
    ignore_case: bool,
) -> CliResult<Vec<GrepMatcher>> {
    compile_grep_patterns_with_options(patterns, kind, ignore_case, false)
}

/// The commit-message slice `--grep` matches: the message body without an
/// embedded `gpgsig` signature block. This is what makes `--grep PGP` miss a
/// signed commit (ADR-LG-02 item 4).
pub fn commit_message_for_grep(message: &str) -> &str {
    if let Some(signature) = crate::utils::commit_msg::parse_commit_msg(message).1 {
        // INVARIANT: the shared parser returns a signature subslice of
        // `message`, ending at a UTF-8 boundary within that string.
        let signature_end =
            signature.as_ptr() as usize - message.as_ptr() as usize + signature.len();
        let after_signature = &message[signature_end..];
        after_signature
            .strip_prefix("\n\n")
            .unwrap_or(after_signature)
    } else {
        message.strip_prefix('\n').unwrap_or(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bre_translation_matches_git_examples() {
        assert_eq!(bre_to_ere("c++ (fix)"), "c\\+\\+ \\(fix\\)");
        assert_eq!(bre_to_ere("foo.bar"), "foo.bar");
        assert_eq!(bre_to_ere(r"a\+"), "a+");
        assert_eq!(bre_to_ere(r"a\{2,\}"), "a{2,}");
        assert_eq!(bre_to_ere(r"\(x\)"), "(x)");
        assert_eq!(bre_to_ere(r"a\|b"), "a|b");
        assert_eq!(bre_to_ere(r"\."), r"\.");
        assert_eq!(bre_to_ere(r"\<foo\>"), r"\<foo\>");
    }

    #[test]
    fn pattern_type_precedence() {
        assert_eq!(
            resolve_pattern_type(Some(GrepPatternType::Fixed), Some("extended"), Some(true)),
            GrepPatternType::Fixed
        );
        assert_eq!(
            resolve_pattern_type(None, Some("extended"), Some(false)),
            GrepPatternType::Extended
        );
        assert_eq!(
            resolve_pattern_type(None, None, Some(true)),
            GrepPatternType::Extended
        );
        assert_eq!(
            resolve_pattern_type(None, None, None),
            GrepPatternType::Basic
        );
    }

    #[test]
    fn basic_dialect_is_literal_for_ere_operators() {
        let re = compile_grep_patterns(&["c++ (fix)".into()], GrepPatternType::Basic, false)
            .expect("literal BRE");
        assert!(re[0].is_match("c++ (fix)").unwrap());
        assert!(!re[0].is_match("cc fix").unwrap());
    }

    #[test]
    fn perl_dialect_supports_lookaround_and_backreferences() {
        // Lookahead (?=...)
        let matchers = compile_grep_patterns(&[r"foo(?=bar)".into()], GrepPatternType::Perl, false)
            .expect("lookahead compiles");
        assert!(matchers[0].is_match("foobar").unwrap());
        assert!(!matchers[0].is_match("foobaz").unwrap());

        // Backreference \1
        let matchers = compile_grep_patterns(&[r"(a)\1".into()], GrepPatternType::Perl, false)
            .expect("backreference compiles");
        assert!(matchers[0].is_match("aa").unwrap());
        assert!(!matchers[0].is_match("ab").unwrap());
    }

    #[test]
    fn perl_dialect_rejects_unsupported_pcre_features() {
        let err =
            compile_grep_patterns(&[r"\Kfoo".into()], GrepPatternType::Perl, false).unwrap_err();
        assert!(err.to_string().contains(r"\K"));

        let err =
            compile_grep_patterns(&[r"(*FAIL)".into()], GrepPatternType::Perl, false).unwrap_err();
        assert!(err.to_string().contains("(*VERB)"));

        let err =
            compile_grep_patterns(&[r"(?R)".into()], GrepPatternType::Perl, false).unwrap_err();
        assert!(err.to_string().contains("recursion"));

        let err = compile_grep_patterns(&[r"(?P>word)".into()], GrepPatternType::Perl, false)
            .unwrap_err();
        assert!(err.to_string().contains("recursion"));

        let err =
            compile_grep_patterns(&[r"(?i)(?R)".into()], GrepPatternType::Perl, false).unwrap_err();
        assert!(err.to_string().contains("recursion"));

        let err =
            compile_grep_patterns(&[r"(?&sub)".into()], GrepPatternType::Perl, false).unwrap_err();
        assert!(err.to_string().contains("recursion"));
    }

    #[test]
    fn perl_dialect_allows_named_captures_and_verb_like_character_classes() {
        // Python-style named capture `(?P<name>...)` and backreference `(?P=name)`
        // are supported by fancy-regex and must not be misclassified as `(?P>name)`.
        let named = compile_grep_patterns(
            &[r"(?P<word>foo)(?P=word)".into()],
            GrepPatternType::Perl,
            false,
        )
        .expect("named capture and backreference compile");
        assert!(named[0].is_match("foofoo").unwrap());
        assert!(!named[0].is_match("foobar").unwrap());

        // `(*` inside a character class or escaped must not trigger `(*VERB)`.
        let char_class = compile_grep_patterns(&[r"[(*)]".into()], GrepPatternType::Perl, false)
            .expect("character class containing (* compiles");
        assert!(char_class[0].is_match("(").unwrap());
        assert!(char_class[0].is_match("*").unwrap());
        assert!(char_class[0].is_match(")").unwrap());
        assert!(!char_class[0].is_match("a").unwrap());

        let escaped = compile_grep_patterns(&[r"\(\*foo".into()], GrepPatternType::Perl, false)
            .expect("escaped (* compiles");
        assert!(escaped[0].is_match("(*foo").unwrap());

        // Unsetting flags like `(?-i)` must not be mistaken for `(?-1)` recursion.
        let flag_unset =
            compile_grep_patterns(&[r"(?i)a(?-i)Foo".into()], GrepPatternType::Perl, false)
                .expect("flag unset compiles");
        assert!(flag_unset[0].is_match("AFoo").unwrap());
        assert!(flag_unset[0].is_match("aFoo").unwrap());
        assert!(!flag_unset[0].is_match("Afoo").unwrap());

        // Extended-mode `(?x)` `# ...\n` comments may contain arbitrary text
        // including `(*FAIL)`, `\K`, or `(?R)`.
        let ext_comment = compile_grep_patterns(
            &["(?x)# (*FAIL) \\K (?R)\nfoo".into()],
            GrepPatternType::Perl,
            false,
        )
        .expect("extended-mode comment compiles");
        assert!(ext_comment[0].is_match("foo").unwrap());
        assert!(!ext_comment[0].is_match("bar").unwrap());

        let scoped_ext = compile_grep_patterns(
            &["(?x:# (*FAIL)\nfoo)bar".into()],
            GrepPatternType::Perl,
            false,
        )
        .expect("scoped extended-mode comment compiles");
        assert!(scoped_ext[0].is_match("foobar").unwrap());

        // Outside the `(?x:...)` scope or after `(?-x)` / `\#`, `#` is no
        // longer a comment so `(*FAIL)` must still be rejected.
        for rejected in [
            "(?x:# comment\nfoo)#(*FAIL)",
            "((?x)# (*FAIL)\nfoo)#(*FAIL)",
            "(?x)(?-x)#(*FAIL)",
            r"(?x)\#(*FAIL)",
            "(?x)[#](*FAIL)",
        ] {
            let err = compile_grep_patterns(&[rejected.into()], GrepPatternType::Perl, false)
                .unwrap_err();
            assert!(
                err.to_string().contains("(*VERB)"),
                "expected (*VERB) rejection for '{rejected}', got: {err}"
            );
        }
    }

    #[test]
    fn pattern_length_limit_is_enforced() {
        let long_pattern = "a".repeat(MAX_PATTERN_LEN + 1);
        let err = compile_grep_patterns(&[long_pattern], GrepPatternType::Perl, false).unwrap_err();
        assert!(err.to_string().contains("exceeds maximum supported length"));
    }

    #[test]
    fn perl_catastrophic_backtracking_hits_limit() {
        let mut builder = fancy_regex::RegexBuilder::new(r"(?i)(a|b|ab)*(?>c)");
        builder.backtrack_limit(10_000);
        let re = builder.build().unwrap();
        let matcher = GrepMatcher {
            pattern: "(?i)(a|b|ab)*(?>c)".to_string(),
            inner: MatcherInner::Perl(re),
        };
        let input = "abababababababababababababababababababababababababababab";
        let err = matcher.is_match(input).unwrap_err();
        assert!(err.to_string().contains("backtracking"));
    }

    #[test]
    fn posix_bracket_escapes_treat_backslash_literally_in_bre_and_ere() {
        for dialect in [GrepPatternType::Basic, GrepPatternType::Extended] {
            let d_set = compile_grep_patterns(&[r"[\d]".into()], dialect, false).expect(r"[\d]");
            assert!(d_set[0].is_match("d").unwrap());
            assert!(d_set[0].is_match(r"\").unwrap());
            assert!(!d_set[0].is_match("0").unwrap());
            assert!(!d_set[0].is_match("123").unwrap());

            let w_set = compile_grep_patterns(&[r"[\w]".into()], dialect, false).expect(r"[\w]");
            assert!(w_set[0].is_match("w").unwrap());
            assert!(w_set[0].is_match(r"\").unwrap());
            assert!(!w_set[0].is_match("d").unwrap());
            assert!(!w_set[0].is_match("0").unwrap());
            assert!(!w_set[0].is_match("_").unwrap());

            let posix_class =
                compile_grep_patterns(&["[[:digit:]]".into()], dialect, false).expect("[:digit:]");
            assert!(posix_class[0].is_match("0").unwrap());
            assert!(!posix_class[0].is_match("d").unwrap());

            let leading_close =
                compile_grep_patterns(&["[]a]".into()], dialect, false).expect("[]a]");
            assert!(leading_close[0].is_match("]").unwrap());
            assert!(leading_close[0].is_match("a").unwrap());
            assert!(!leading_close[0].is_match("b").unwrap());
        }

        // Perl dialect keeps PCRE `\d` inside `[...]`.
        let pcre_d = compile_grep_patterns(&[r"[\d]".into()], GrepPatternType::Perl, false)
            .expect("PCRE [\\d]");
        assert!(pcre_d[0].is_match("123").unwrap());
        assert!(!pcre_d[0].is_match("d").unwrap());
    }
}

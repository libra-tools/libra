//! Git-compatible color value and `color.*` boolean/when parsing (ADR-GP-08).

use std::fmt;

/// ANSI reset sequence emitted by Git (`GIT_COLOR_RESET`).
pub(crate) const GIT_COLOR_RESET: &str = "\x1b[m";

/// Default ANSI escape sequences matching Git's `grep` color slots.
pub(crate) const GIT_COLOR_RED_BOLD: &str = "\x1b[1;31m";
pub(crate) const GIT_COLOR_GREEN: &str = "\x1b[32m";
pub(crate) const GIT_COLOR_MAGENTA: &str = "\x1b[35m";
pub(crate) const GIT_COLOR_CYAN: &str = "\x1b[36m";

/// Error returned when a Git color value string cannot be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitColorError {
    value: String,
}

impl GitColorError {
    pub(crate) fn value(&self) -> &str {
        &self.value
    }
}

impl fmt::Display for GitColorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid color value: {}", self.value)
    }
}

impl std::error::Error for GitColorError {}

/// Parse a Git color specification into its SGR ANSI escape sequence.
///
/// Matches Git's `color_parse_mem` byte for byte:
/// - `""` or `"normal"` returns `Ok("")`
/// - `"bold red"` returns `Ok("\x1b[1;31m")`
/// - `"black yellow"` returns `Ok("\x1b[30;43m")`
/// - `"#ff0000"` returns `Ok("\x1b[38;2;255;0;0m")`
/// - invalid specifications return `Err(GitColorError)`
pub(crate) fn parse_git_color(value: &str) -> Result<String, GitColorError> {
    crate::utils::config_color::parse_color_value(value).map_err(|_| GitColorError {
        value: value.to_string(),
    })
}

/// Resolved `color.<cmd>` / `color.ui` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GitColorWhen {
    Always,
    Never,
    Auto,
}

/// Parse a Git `color.<cmd>` or `color.ui` config value (`always`, `never`,
/// `auto`, or Git boolean/integer: truthy -> `Auto`, falsy -> `Never`).
pub(crate) fn parse_git_color_when(value: &str) -> Option<GitColorWhen> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Some(GitColorWhen::Never);
    }
    if trimmed.eq_ignore_ascii_case("always") {
        return Some(GitColorWhen::Always);
    }
    if trimmed.eq_ignore_ascii_case("never") {
        return Some(GitColorWhen::Never);
    }
    if trimmed.eq_ignore_ascii_case("auto") {
        return Some(GitColorWhen::Auto);
    }
    if trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("yes")
        || trimmed.eq_ignore_ascii_case("on")
    {
        return Some(GitColorWhen::Auto);
    }
    if trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
        || trimmed.eq_ignore_ascii_case("off")
    {
        return Some(GitColorWhen::Never);
    }
    if let Ok(num) = trimmed.parse::<i64>() {
        return Some(if num == 0 {
            GitColorWhen::Never
        } else {
            GitColorWhen::Auto
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_git_colors_and_attributes() {
        assert_eq!(
            parse_git_color("bold red").ok().as_deref(),
            Some("\x1b[1;31m")
        );
        assert_eq!(
            parse_git_color("black yellow").ok().as_deref(),
            Some("\x1b[30;43m")
        );
        assert_eq!(
            parse_git_color("#ff0000").ok().as_deref(),
            Some("\x1b[38;2;255;0;0m")
        );
        assert_eq!(parse_git_color("bold").ok().as_deref(), Some("\x1b[1m"));
        assert_eq!(parse_git_color("normal").ok().as_deref(), Some(""));
        assert_eq!(parse_git_color("").ok().as_deref(), Some(""));
        assert!(parse_git_color("bogus").is_err());
    }

    #[test]
    fn parses_git_color_when_and_booleans() {
        assert_eq!(parse_git_color_when("always"), Some(GitColorWhen::Always));
        assert_eq!(parse_git_color_when("ALWAYS"), Some(GitColorWhen::Always));
        assert_eq!(parse_git_color_when("never"), Some(GitColorWhen::Never));
        assert_eq!(parse_git_color_when("auto"), Some(GitColorWhen::Auto));
        assert_eq!(parse_git_color_when("true"), Some(GitColorWhen::Auto));
        assert_eq!(parse_git_color_when("yes"), Some(GitColorWhen::Auto));
        assert_eq!(parse_git_color_when("on"), Some(GitColorWhen::Auto));
        assert_eq!(parse_git_color_when("1"), Some(GitColorWhen::Auto));
        assert_eq!(parse_git_color_when("2"), Some(GitColorWhen::Auto));
        assert_eq!(parse_git_color_when("false"), Some(GitColorWhen::Never));
        assert_eq!(parse_git_color_when("no"), Some(GitColorWhen::Never));
        assert_eq!(parse_git_color_when("off"), Some(GitColorWhen::Never));
        assert_eq!(parse_git_color_when("0"), Some(GitColorWhen::Never));
        assert_eq!(parse_git_color_when(""), Some(GitColorWhen::Never));
        assert_eq!(parse_git_color_when("bogus"), None);
    }
}

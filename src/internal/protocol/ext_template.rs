//! Git `git-remote-ext` (`ext::`) command-template parser (issues/1048, ADR-I1048-03).
//!
//! Mirrors Git's `builtin/remote-ext.c` `strip_escapes` / `parse_argv` rules:
//! - Strips the `ext::` prefix; an empty template is rejected.
//! - Splits on unescaped ASCII space (`' '`) one byte at a time, so repeated
//!   spaces and leading/trailing spaces preserve empty argument elements.
//! - Expands escape/placeholder sequences inside a token:
//!   - `% ` -> literal space `' '` (does not split the argument)
//!   - `%%` -> literal `'%'`
//!   - `%s` -> service name without the `git-` prefix (`upload-pack` / `receive-pack`)
//!   - `%S` -> full service name (`git-upload-pack` / `git-receive-pack`)
//!   - `%G`, `%V` -> rejected as unsupported git:// header placeholders
//!   - any other `%<ch>` or trailing bare `%` -> rejected as a template error
//! - Shell metacharacters (`;`, `$HOME`, quotes, etc.) are never interpreted;
//!   the returned `(program, args)` vector is intended for direct `Command::new`.

use std::fmt;

use crate::git_protocol::ServiceType;

/// Parsed `ext::` command vector ready for direct `std::process::Command` execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtCommand {
    /// Executable program (`argv[0]`).
    pub program: String,
    /// Arguments passed verbatim after `program` (`argv[1..]`).
    pub args: Vec<String>,
}

/// Failure while parsing an `ext::` transport template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtTemplateError {
    /// Input does not begin with `ext::`.
    MissingPrefix,
    /// Nothing follows the `ext::` prefix.
    EmptyTemplate,
    /// Unsupported `%G` or `%V` placeholder.
    UnsupportedPlaceholder(char),
    /// Unknown `%<ch>` escape sequence.
    UnknownPlaceholder(char),
    /// Dangling `%` at the end of the template.
    TruncatedEscape,
}

impl fmt::Display for ExtTemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingPrefix => write!(f, "ext:: remote spec must start with 'ext::'"),
            Self::EmptyTemplate => write!(f, "empty ext:: command template"),
            Self::UnsupportedPlaceholder(ch) => {
                write!(f, "unsupported ext:: placeholder '%{ch}'")
            }
            Self::UnknownPlaceholder(ch) => {
                write!(f, "unknown ext:: placeholder '%{ch}'")
            }
            Self::TruncatedEscape => {
                write!(f, "incomplete '%' escape at end of ext:: template")
            }
        }
    }
}

impl std::error::Error for ExtTemplateError {}

fn service_names(service: ServiceType) -> (&'static str, &'static str) {
    match service {
        ServiceType::UploadPack => ("upload-pack", "git-upload-pack"),
        ServiceType::ReceivePack => ("receive-pack", "git-receive-pack"),
    }
}

/// Parse an `ext::` transport specification into a program and argument vector
/// for `service` without spawning any child process or invoking a shell.
pub fn parse_ext_template(
    spec: &str,
    service: ServiceType,
) -> Result<ExtCommand, ExtTemplateError> {
    let template = spec
        .strip_prefix("ext::")
        .ok_or(ExtTemplateError::MissingPrefix)?;
    if template.is_empty() {
        return Err(ExtTemplateError::EmptyTemplate);
    }

    let (short_service, full_service) = service_names(service);
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut chars = template.chars();

    while let Some(ch) = chars.next() {
        match ch {
            ' ' => {
                tokens.push(std::mem::take(&mut current));
            }
            '%' => match chars.next() {
                Some(' ') => current.push(' '),
                Some('%') => current.push('%'),
                Some('s') => current.push_str(short_service),
                Some('S') => current.push_str(full_service),
                Some(unsupported @ ('G' | 'V')) => {
                    return Err(ExtTemplateError::UnsupportedPlaceholder(unsupported));
                }
                Some(other) => return Err(ExtTemplateError::UnknownPlaceholder(other)),
                None => return Err(ExtTemplateError::TruncatedEscape),
            },
            other => current.push(other),
        }
    }
    tokens.push(current);

    let mut iter = tokens.into_iter();
    let program = iter.next().ok_or(ExtTemplateError::EmptyTemplate)?;
    let args = iter.collect();
    Ok(ExtCommand { program, args })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_unescaped_space() {
        let parsed = parse_ext_template("ext::prog arg", ServiceType::UploadPack)
            .expect("single unescaped space should separate program and argument");
        assert_eq!(parsed.program, "prog");
        assert_eq!(parsed.args, vec!["arg"]);
    }

    #[test]
    fn preserves_empty_arguments_for_repeated_spaces() {
        let parsed = parse_ext_template("ext::prog  arg", ServiceType::UploadPack)
            .expect("repeated unescaped spaces should preserve empty argument slots");
        assert_eq!(parsed.program, "prog");
        assert_eq!(parsed.args, vec!["", "arg"]);
    }

    #[test]
    fn literal_space_placeholder() {
        let parsed = parse_ext_template("ext::prog a% b", ServiceType::UploadPack)
            .expect("escaped space should stay inside a single argument");
        assert_eq!(parsed.program, "prog");
        assert_eq!(parsed.args, vec!["a b"]);
    }

    #[test]
    fn short_service_placeholder() {
        let parsed = parse_ext_template("ext::prog %s", ServiceType::UploadPack)
            .expect("%s should expand to upload-pack");
        assert_eq!(parsed.program, "prog");
        assert_eq!(parsed.args, vec!["upload-pack"]);
    }

    #[test]
    fn full_service_placeholder() {
        let parsed = parse_ext_template("ext::prog %S", ServiceType::UploadPack)
            .expect("%S should expand to git-upload-pack");
        assert_eq!(parsed.program, "prog");
        assert_eq!(parsed.args, vec!["git-upload-pack"]);
    }

    #[test]
    fn percent_escape() {
        let parsed = parse_ext_template("ext::prog %%", ServiceType::UploadPack)
            .expect("%% should expand to a single literal %");
        assert_eq!(parsed.program, "prog");
        assert_eq!(parsed.args, vec!["%"]);
    }

    #[test]
    fn percent_g_rejected() {
        let err = parse_ext_template("ext::prog %G", ServiceType::UploadPack)
            .expect_err("%G placeholder must be rejected");
        assert_eq!(err, ExtTemplateError::UnsupportedPlaceholder('G'));
    }

    #[test]
    fn percent_v_rejected() {
        let err = parse_ext_template("ext::prog %V", ServiceType::UploadPack)
            .expect_err("%V placeholder must be rejected");
        assert_eq!(err, ExtTemplateError::UnsupportedPlaceholder('V'));
    }

    #[test]
    fn unknown_placeholder_rejected() {
        let err = parse_ext_template("ext::prog %z", ServiceType::UploadPack)
            .expect_err("unknown placeholder must be rejected");
        assert_eq!(err, ExtTemplateError::UnknownPlaceholder('z'));
    }

    #[test]
    fn truncated_percent_rejected() {
        let err = parse_ext_template("ext::prog arg%", ServiceType::UploadPack)
            .expect_err("trailing bare % must be rejected");
        assert_eq!(err, ExtTemplateError::TruncatedEscape);
    }

    #[test]
    fn leading_space_empty_argument() {
        let parsed = parse_ext_template("ext:: prog arg", ServiceType::UploadPack)
            .expect("leading space should produce an empty first argument");
        assert_eq!(parsed.program, "");
        assert_eq!(parsed.args, vec!["prog", "arg"]);
    }

    #[test]
    fn trailing_space_empty_argument() {
        let parsed = parse_ext_template("ext::prog arg ", ServiceType::UploadPack)
            .expect("trailing space should produce an empty trailing argument");
        assert_eq!(parsed.program, "prog");
        assert_eq!(parsed.args, vec!["arg", ""]);
    }

    #[test]
    fn empty_template_rejected() {
        let err = parse_ext_template("ext::", ServiceType::UploadPack)
            .expect_err("empty ext:: template must be rejected");
        assert_eq!(err, ExtTemplateError::EmptyTemplate);
    }
}

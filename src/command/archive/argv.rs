//! Single raw `OsString` argv projector for `libra archive` (ADR-AR-03, AR-03,
//! AR-04, AR-05, AR-08, AR-18).
//!
//! Performs one authoritative pass over the `archive` subcommand's argument
//! slice while preserving raw `OsString` bytes (including non-UTF-8 paths on
//! Unix), recording ordered `--prefix` / `--add-file` / `--add-virtual-file`
//! events, translating archive-local `--end-of-options` and `-0`..`-9`
//! compression shorthands before option termination, and normalizing separated
//! option values into attached `--opt=<val>` form so hyphen-prefixed values
//! (such as `-0` or `--`) are never misclassified as flags or terminators.

use std::ffi::{OsStr, OsString};

/// One ordered prefix / extra-file event captured from raw `archive` argv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ArchiveOrderedEvent {
    /// A `--prefix` option (empty value resets the active prefix).
    Prefix(OsString),
    /// An `--add-file` option together with the `--prefix` active at that point.
    AddFile {
        path: OsString,
        prefix: Option<OsString>,
    },
    /// An `--add-virtual-file` option together with the `--prefix` active at that point.
    AddVirtualFile {
        spec: OsString,
        prefix: Option<OsString>,
    },
}

/// Output of [`project_archive_argv`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ArchiveArgvProjection {
    /// Rewritten argv forwarded to `Cli::try_parse_from`.
    pub(crate) argv: Vec<OsString>,
    /// True when the invocation targets the `archive` subcommand.
    pub(crate) is_archive: bool,
    /// Ordered prefix / extra-file / virtual-file events in argv appearance order.
    pub(crate) events: Vec<ArchiveOrderedEvent>,
    /// Active `--prefix` after the final `--prefix` option (`None` if unset or reset to empty).
    pub(crate) final_tree_prefix: Option<OsString>,
    /// Last valid compression level (`0..=9`) seen across `-0`..`-9` and `--compression-level`.
    pub(crate) compression_level: Option<u32>,
    /// Whether any `-0`..`-9` or `--compression-level` flag appeared before termination.
    pub(crate) has_compression_level_flag: bool,
    /// Whether archive-local `--end-of-options` terminated option scanning.
    pub(crate) saw_end_of_options: bool,
    /// Raw tokens captured verbatim after `--` or `--end-of-options`.
    pub(crate) post_terminator_positionals: Vec<OsString>,
}

impl ArchiveArgvProjection {
    fn unchanged(argv: Vec<OsString>) -> Self {
        Self {
            argv,
            is_archive: false,
            events: Vec::new(),
            final_tree_prefix: None,
            compression_level: None,
            has_compression_level_flag: false,
            saw_end_of_options: false,
            post_terminator_positionals: Vec::new(),
        }
    }
}

#[cfg(unix)]
pub(crate) fn os_str_bytes(value: &OsStr) -> Option<&[u8]> {
    use std::os::unix::ffi::OsStrExt;
    Some(value.as_bytes())
}

#[cfg(not(unix))]
pub(crate) fn os_str_bytes(value: &OsStr) -> Option<&[u8]> {
    value.to_str().map(str::as_bytes)
}

#[cfg(unix)]
pub(crate) fn os_string_from_bytes(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes.to_vec())
}

#[cfg(not(unix))]
pub(crate) fn os_string_from_bytes(bytes: &[u8]) -> OsString {
    OsString::from(String::from_utf8_lossy(bytes).into_owned())
}

fn join_long_option(flag_with_eq: &str, value: &OsStr) -> OsString {
    let mut joined = OsString::with_capacity(flag_with_eq.len() + value.len());
    joined.push(flag_with_eq);
    joined.push(value);
    joined
}

fn parse_valid_level_bytes(bytes: &[u8]) -> Option<u32> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&level| level <= 9)
}

fn record_prefix(
    active_prefix: &mut Option<OsString>,
    events: &mut Vec<ArchiveOrderedEvent>,
    value: OsString,
) {
    events.push(ArchiveOrderedEvent::Prefix(value.clone()));
    *active_prefix = if value.is_empty() { None } else { Some(value) };
}

/// Long options recognized by `libra archive` that always require a value.
const VALUED_LONG_OPTIONS: &[(&[u8], &str)] = &[
    (b"--prefix", "--prefix="),
    (b"--add-file", "--add-file="),
    (b"--add-virtual-file", "--add-virtual-file="),
    (b"--compression-level", "--compression-level="),
    (b"--format", "--format="),
    (b"--output", "--output="),
    (b"--mtime", "--mtime="),
    (b"--remote", "--remote="),
    (b"--exec", "--exec="),
];

/// Project raw `argv` for the `archive` subcommand.
///
/// `subcommand_pos` is the `(index, from_double_dash)` tuple computed by the
/// CLI's root subcommand locator so global option arity is never duplicated.
/// Invocations for any other subcommand are returned unchanged.
pub(crate) fn project_archive_argv(
    args: Vec<OsString>,
    subcommand_pos: Option<(usize, bool)>,
) -> ArchiveArgvProjection {
    let Some((archive_index, from_double_dash)) = subcommand_pos else {
        return ArchiveArgvProjection::unchanged(args);
    };
    if !matches!(
        args.get(archive_index).and_then(|s| s.to_str()),
        Some("archive")
    ) {
        return ArchiveArgvProjection::unchanged(args);
    }

    let mut out = Vec::with_capacity(args.len() + 2);
    if from_double_dash {
        for (idx, arg) in args.iter().enumerate().take(archive_index + 1) {
            if idx + 1 == archive_index && arg == "--" {
                continue;
            }
            out.push(arg.clone());
        }
    } else {
        out.extend(args.iter().take(archive_index + 1).cloned());
    }

    let slice = &args[archive_index + 1..];
    let mut events = Vec::new();
    let mut active_prefix: Option<OsString> = None;
    let mut compression_level: Option<u32> = None;
    let mut has_compression_level_flag = false;
    let mut saw_end_of_options = false;
    let mut post_terminator_positionals = Vec::new();
    let mut after_terminator = false;

    let mut i = 0;
    while i < slice.len() {
        let token = &slice[i];
        if after_terminator {
            post_terminator_positionals.push(token.clone());
            out.push(token.clone());
            i += 1;
            continue;
        }

        let Some(bytes) = os_str_bytes(token) else {
            out.push(token.clone());
            i += 1;
            continue;
        };

        // Standard `--` ends option scanning verbatim.
        if bytes == b"--" {
            after_terminator = true;
            out.push(token.clone());
            i += 1;
            continue;
        }

        // Archive-local `--end-of-options` ends option scanning and maps to `--`
        // for clap so trailing tokens (including `-0` or `blah`) are parsed as
        // positional arguments rather than flags.
        if bytes == b"--end-of-options" {
            after_terminator = true;
            saw_end_of_options = true;
            out.push(OsString::from("--"));
            i += 1;
            continue;
        }

        // Single-digit compression shorthand `-0`..`-9` (AR-05). Multi-digit
        // forms like `-10` are NOT rewritten and fall through to clap to fail
        // closed.
        if bytes.len() == 2 && bytes[0] == b'-' && bytes[1].is_ascii_digit() {
            let level = u32::from(bytes[1] - b'0');
            compression_level = Some(level);
            has_compression_level_flag = true;
            out.push(OsString::from(format!("--compression-level={level}")));
            i += 1;
            continue;
        }

        // Attached `--name=<value>` form (raw bytes preserved on Unix).
        if let Some((flag_bytes, _)) = VALUED_LONG_OPTIONS
            .iter()
            .find(|(_, eq_prefix)| bytes.starts_with(eq_prefix.as_bytes()))
        {
            let value_bytes = &bytes[flag_bytes.len() + 1..];
            match *flag_bytes {
                b"--prefix" => {
                    record_prefix(
                        &mut active_prefix,
                        &mut events,
                        os_string_from_bytes(value_bytes),
                    );
                }
                b"--add-file" => {
                    events.push(ArchiveOrderedEvent::AddFile {
                        path: os_string_from_bytes(value_bytes),
                        prefix: active_prefix.clone(),
                    });
                }
                b"--add-virtual-file" => {
                    events.push(ArchiveOrderedEvent::AddVirtualFile {
                        spec: os_string_from_bytes(value_bytes),
                        prefix: active_prefix.clone(),
                    });
                }
                b"--compression-level" => {
                    has_compression_level_flag = true;
                    if let Some(level) = parse_valid_level_bytes(value_bytes) {
                        compression_level = Some(level);
                    }
                }
                _ => {}
            }
            out.push(token.clone());
            i += 1;
            continue;
        }

        // Separated `--name <value>` form: consume the following token FIRST
        // before testing whether it looks like `-0`, `--`, or `--end-of-options`.
        if let Some((flag_bytes, flag_eq)) =
            VALUED_LONG_OPTIONS.iter().find(|(flag, _)| bytes == *flag)
        {
            if let Some(val) = slice.get(i + 1) {
                match *flag_bytes {
                    b"--prefix" => {
                        record_prefix(&mut active_prefix, &mut events, val.clone());
                    }
                    b"--add-file" => {
                        events.push(ArchiveOrderedEvent::AddFile {
                            path: val.clone(),
                            prefix: active_prefix.clone(),
                        });
                    }
                    b"--add-virtual-file" => {
                        events.push(ArchiveOrderedEvent::AddVirtualFile {
                            spec: val.clone(),
                            prefix: active_prefix.clone(),
                        });
                    }
                    b"--compression-level" => {
                        has_compression_level_flag = true;
                        if let Some(val_bytes) = os_str_bytes(val)
                            && let Some(level) = parse_valid_level_bytes(val_bytes)
                        {
                            compression_level = Some(level);
                        }
                    }
                    _ => {}
                }
                out.push(join_long_option(flag_eq, val));
                i += 2;
            } else {
                // Missing required separated value: leave verbatim for clap fail-closed error.
                out.push(token.clone());
                i += 1;
            }
            continue;
        }

        // Long boolean flags never consume a following token.
        if matches!(
            bytes,
            b"--list" | b"--verbose" | b"--worktree-attributes" | b"--help"
        ) {
            out.push(token.clone());
            i += 1;
            continue;
        }

        // Short flags (`-l`, `-v`, `-f`, `-o`, attached `-fVAL`/`-oVAL`, or
        // clusters such as `-lv`, `-vfzip`, `-voFILE`). Unknown short flags are
        // passed verbatim to clap so they fail closed without consuming the
        // next token.
        if bytes.len() >= 2 && bytes[0] == b'-' && bytes[1] != b'-' {
            let rest = &bytes[1..];
            let mut bool_prefix: Vec<u8> = Vec::new();
            let mut handled = false;
            let mut unknown = false;

            for (pos, &ch) in rest.iter().enumerate() {
                match ch {
                    b'l' | b'v' => bool_prefix.push(ch),
                    b'f' | b'o' => {
                        let flag_eq = if ch == b'f' { "--format=" } else { "--output=" };
                        for &b in &bool_prefix {
                            out.push(OsString::from(if b == b'l' { "-l" } else { "-v" }));
                        }
                        if pos + 1 < rest.len() {
                            // Attached value (`-fzip`, `-oFILE`, `-o<non-utf8>`).
                            let val = os_string_from_bytes(&rest[pos + 1..]);
                            out.push(join_long_option(flag_eq, &val));
                            i += 1;
                        } else if let Some(val) = slice.get(i + 1) {
                            // Separated value (`-f zip`, `-o -0`, `-o --`).
                            out.push(join_long_option(flag_eq, val));
                            i += 2;
                        } else {
                            // Missing value after `-f`/`-o`: forward verbatim for clap error.
                            out.push(OsString::from(if ch == b'f' { "-f" } else { "-o" }));
                            i += 1;
                        }
                        handled = true;
                        break;
                    }
                    _ => {
                        unknown = true;
                        break;
                    }
                }
            }

            if handled {
                continue;
            }
            if unknown || !bool_prefix.is_empty() {
                // Pure boolean cluster (`-l`, `-v`, `-lv`) or unknown short flag
                // (passed verbatim for clap to handle/reject); never consumes
                // the following token.
                out.push(token.clone());
                i += 1;
                continue;
            }
        }

        // Positional token or unknown `--...` option: forward verbatim.
        out.push(token.clone());
        i += 1;
    }

    ArchiveArgvProjection {
        argv: out,
        is_archive: true,
        events,
        final_tree_prefix: active_prefix,
        compression_level,
        has_compression_level_flag,
        saw_end_of_options,
        post_terminator_positionals,
    }
}

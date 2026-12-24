//! NTFS path safety and Windows MAX_PATH policy for worktree materialization.

#[cfg(windows)]
use std::{
    ffi::OsString,
    path::{Component, PathBuf, Prefix},
};
use std::{fmt, path::Path};

/// Win32 `MAX_PATH`, including the terminating NUL. Paths of 260 or more UTF-16
/// code units are rejected unless `core.longpaths` is enabled.
pub const WINDOWS_MAX_PATH: usize = 260;

/// Policy controlling worktree path validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NtfsPathPolicy {
    pub protect_ntfs: bool,
    pub longpaths: bool,
    pub enforce_max_path: bool,
}

impl NtfsPathPolicy {
    /// Load the active `core.protectNTFS` and `core.longpaths` settings.
    pub async fn from_config() -> crate::utils::error::CliResult<Self> {
        let protect_ntfs = crate::internal::config::core_protect_ntfs().await?;
        let longpaths = crate::internal::config::core_longpaths().await?;
        Ok(Self {
            protect_ntfs,
            longpaths,
            enforce_max_path: cfg!(windows),
        })
    }

    /// Platform defaults used before configuration is read.
    pub fn platform_default() -> Self {
        Self {
            protect_ntfs: cfg!(windows),
            longpaths: false,
            enforce_max_path: cfg!(windows),
        }
    }
}

/// A path rejected by the NTFS or Windows path-length policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NtfsPathViolation {
    pub path: String,
    pub reason: String,
    pub is_long_path: bool,
}

impl fmt::Display for NtfsPathViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.reason)
    }
}

/// Whether a component names a Windows reserved device (`CON`, `NUL.txt`, ...).
pub fn is_windows_reserved_device_name(component: &str) -> bool {
    let stem = component
        .split_once('.')
        .map_or(component, |(stem, _)| stem)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "COM\u{00b9}"
            | "COM\u{00b2}"
            | "COM\u{00b3}"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
            | "LPT\u{00b9}"
            | "LPT\u{00b2}"
            | "LPT\u{00b3}"
    )
}

const NTFS_DOTMETA_TARGETS: [&str; 5] =
    ["libra", "git", "gitmodules", "gitattributes", "gitignore"];

/// Whether a component is `.libra`/`.git` or an NTFS 8.3 short-name alias for
/// one of the protected dot-prefixed metadata files.
///
/// Literal `.gitignore`, `.gitattributes`, and `.gitmodules` are legitimate
/// tracked worktree files and are allowed; only their 8.3 aliases are rejected.
pub fn is_ntfs_dotmeta_alias(component: &str) -> bool {
    let before_ads = component
        .split_once(':')
        .map_or(component, |(before, _)| before);
    let trimmed = before_ads.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.eq_ignore_ascii_case(".libra") || trimmed.eq_ignore_ascii_case(".git") {
        return true;
    }
    let candidate = trimmed.strip_prefix('.').unwrap_or(trimmed);
    NTFS_DOTMETA_TARGETS
        .iter()
        .any(|target| is_ntfs_short_name_for(candidate, target, true))
}

fn ntfs_83_hash_4hex(full_name: &str) -> [u8; 4] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut checksum: u16 = 0;
    for b in full_name.bytes() {
        checksum = checksum.wrapping_mul(0x25).wrapping_add(u16::from(b));
    }
    let prod = i32::from(checksum).wrapping_mul(314_159_269);
    let abs_prod = prod.unsigned_abs();
    let reduced = (abs_prod % 1_000_000_007) as u16;
    [
        HEX[(reduced & 0x0f) as usize],
        HEX[((reduced >> 4) & 0x0f) as usize],
        HEX[((reduced >> 8) & 0x0f) as usize],
        HEX[((reduced >> 12) & 0x0f) as usize],
    ]
}

fn is_ntfs_short_name_for(candidate: &str, target: &str, dot_prefixed: bool) -> bool {
    let Some((base_raw, after_tilde)) = candidate.rsplit_once('~') else {
        return false;
    };
    let digits_len = after_tilde
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digits_len == 0 || digits_len > 6 {
        return false;
    }
    let digits_str = &after_tilde[..digits_len];
    if digits_str.starts_with('0') {
        return false;
    }
    let rest_after_digits = &after_tilde[digits_len..];
    if !rest_after_digits.is_empty() && !rest_after_digits.starts_with('.') {
        return false;
    }
    if !base_raw.is_ascii() {
        return false;
    }
    let base_clean: String = base_raw
        .bytes()
        .filter(|&b| b != b'.' && b != b' ')
        .map(|b| (b as char).to_ascii_lowercase())
        .collect();
    let max_prefix = 7usize.saturating_sub(digits_len);
    if base_clean.is_empty() || max_prefix == 0 || base_clean.len() > max_prefix {
        return false;
    }
    let target_clean: String = target
        .bytes()
        .filter(|&b| b != b'.' && b != b' ')
        .map(|b| (b as char).to_ascii_lowercase())
        .collect();
    if target_clean.is_empty() {
        return false;
    }
    // Direct NTFS 8.3 form: only the exact prefix that fits before `~N`.
    let direct_prefix_len = target_clean.len().min(max_prefix);
    if base_clean.len() == direct_prefix_len && target_clean.starts_with(&base_clean) {
        return true;
    }
    // Hashed NTFS 8.3 form (Windows `RtlGenerate8dot3Name` checksum + Git's
    // truncation rule as `~N` grows).
    if target_clean.len() < 2 || digits_len > 4 {
        return false;
    }
    let expected_hashed_len = 7 - digits_len;
    if base_clean.len() != expected_hashed_len {
        return false;
    }
    let lower_full = if dot_prefixed {
        format!(".{target}")
    } else {
        target.to_string()
    };
    let upper_full = lower_full.to_ascii_uppercase();
    let head = &target_clean.as_bytes()[..2];
    for hash4 in [
        ntfs_83_hash_4hex(&lower_full),
        ntfs_83_hash_4hex(&upper_full),
    ] {
        let hashed_base = [head[0], head[1], hash4[0], hash4[1], hash4[2], hash4[3]];
        if base_clean.as_bytes() == &hashed_base[..expected_hashed_len] {
            return true;
        }
    }
    false
}

/// Validate a repository-relative path against NTFS portability rules.
pub fn validate_ntfs_path(rel_path: &str) -> Result<(), NtfsPathViolation> {
    let normalized = crate::utils::index_path::normalize(rel_path);
    let violation = |reason: String| NtfsPathViolation {
        path: normalized.as_ref().to_string(),
        reason,
        is_long_path: false,
    };

    for component in normalized.as_ref().split('/') {
        if component.is_empty() || component == "." || component == ".." {
            continue;
        }
        if component.contains('\\') {
            return Err(violation(format!(
                "component {component:?} contains a backslash"
            )));
        }
        if component.contains(':') {
            return Err(violation(format!(
                "component {component:?} contains ':' (NTFS alternate data stream or drive prefix)"
            )));
        }
        if let Some(ch) = component
            .chars()
            .find(|&ch| matches!(ch, '<' | '>' | '"' | '|' | '?' | '*'))
        {
            return Err(violation(format!(
                "component {component:?} contains the Windows-forbidden character {ch:?}"
            )));
        }
        if let Some(ch) = component.chars().find(|&ch| ch.is_control()) {
            return Err(violation(format!(
                "component {component:?} contains the control character U+{:04X}",
                u32::from(ch)
            )));
        }
        if component.ends_with('.') || component.ends_with(' ') {
            return Err(violation(format!(
                "component {component:?} has a trailing dot or space"
            )));
        }
        if is_windows_reserved_device_name(component) {
            return Err(violation(format!(
                "component {component:?} is a Windows reserved device name"
            )));
        }
        if is_ntfs_dotmeta_alias(component) {
            return Err(violation(format!(
                "component {component:?} is an NTFS alias for protected metadata"
            )));
        }
    }
    Ok(())
}

/// Apply the configured NTFS and Windows path-length policy to one worktree path.
pub fn validate_worktree_path(
    workdir: &Path,
    rel_path: &str,
    policy: &NtfsPathPolicy,
) -> Result<(), NtfsPathViolation> {
    if policy.protect_ntfs {
        validate_ntfs_path(rel_path)?;
    }
    if policy.enforce_max_path && !policy.longpaths {
        let stripped = crate::utils::util::strip_verbatim_prefix(workdir);
        let base = stripped.to_string_lossy();
        let base = base.as_ref();
        let normalized = crate::utils::index_path::normalize(rel_path);
        let norm_rel = normalized.as_ref().trim_start_matches('/');
        let sep = usize::from(
            !base.is_empty()
                && !base.ends_with('/')
                && !base.ends_with('\\')
                && !norm_rel.is_empty(),
        );
        let total = base.encode_utf16().count() + sep + norm_rel.encode_utf16().count();
        if total >= WINDOWS_MAX_PATH {
            return Err(NtfsPathViolation {
                path: norm_rel.to_string(),
                reason: format!("path length {total} exceeds Windows MAX_PATH (259 characters)"),
                is_long_path: true,
            });
        }
    }
    Ok(())
}

fn guard_worktree_paths_with_policy<S: AsRef<str>>(
    workdir: &Path,
    rel_paths: &[S],
    policy: &NtfsPathPolicy,
) -> crate::utils::error::CliResult<()> {
    use crate::utils::error::{CliError, StableErrorCode};

    if !policy.protect_ntfs && (!policy.enforce_max_path || policy.longpaths) {
        return Ok(());
    }

    let mut violations = Vec::new();
    let mut total_violations = 0usize;
    let mut any_ntfs = false;
    let mut any_long = false;
    for rel_path in rel_paths {
        let rel_path: &str = rel_path.as_ref();
        if let Err(violation) = validate_worktree_path(workdir, rel_path, policy) {
            total_violations += 1;
            any_ntfs |= !violation.is_long_path;
            any_long |= violation.is_long_path;
            if violations.len() < 10 {
                violations.push(violation);
            }
        }
    }
    if total_violations == 0 {
        return Ok(());
    }

    let mut message =
        format!("refusing to materialize {total_violations} unsafe worktree path(s):");
    for violation in &violations {
        message.push_str("\n  ");
        message.push_str(&violation.to_string());
    }
    if total_violations > violations.len() {
        message.push_str(&format!(
            "\n  ... and {} more",
            total_violations - violations.len()
        ));
    }

    let mut error = CliError::failure(message).with_stable_code(StableErrorCode::CliInvalidTarget);
    match (any_ntfs, any_long) {
        (true, true) => {
            error = error.with_hint(concat!(
                "set core.protectNTFS=false to allow NTFS-unsafe names; ",
                "set core.longpaths=true to allow paths beyond Windows MAX_PATH",
            ));
        }
        (true, false) => {
            error = error.with_hint("set core.protectNTFS=false to allow this NTFS-unsafe path");
        }
        (false, true) => {
            error =
                error.with_hint("set core.longpaths=true to allow paths beyond Windows MAX_PATH");
        }
        (false, false) => {}
    }
    Err(error)
}

/// Validate worktree paths against the active configuration before materializing them.
pub async fn guard_worktree_paths<S: AsRef<str>>(
    workdir: &Path,
    rel_paths: &[S],
) -> crate::utils::error::CliResult<()> {
    if rel_paths.is_empty() {
        return Ok(());
    }
    let policy = NtfsPathPolicy::from_config().await?;
    guard_worktree_paths_with_policy(workdir, rel_paths, &policy)
}

/// Validate one worktree path against the active configuration.
pub async fn guard_single_worktree_path(
    workdir: &Path,
    rel_path: &str,
) -> crate::utils::error::CliResult<()> {
    guard_worktree_paths(workdir, &[rel_path]).await
}

/// Convert a long absolute Windows path to its extended-length spelling so
/// filesystem calls work even when Win32 long paths are not enabled globally.
///
/// `extra_units` reserves UTF-16 code units for a suffix that the caller will
/// append before handing the path to Win32. This matters for operations such
/// as temporary-file creation that add a fixed-length filename after selecting
/// the directory.
#[cfg(windows)]
pub(crate) fn to_extended_length_path_if_needed_with_margin(
    path: &Path,
    extra_units: usize,
) -> PathBuf {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    const BACKSLASH: u16 = b'\\' as u16;
    const SLASH: u16 = b'/' as u16;
    const EXTENDED_PREFIX: [u16; 4] = [BACKSLASH, BACKSLASH, b'?' as u16, BACKSLASH];
    const DEVICE_PREFIX: [u16; 4] = [BACKSLASH, BACKSLASH, b'.' as u16, BACKSLASH];
    const UNC_EXTENDED_PREFIX: [u16; 8] = [
        BACKSLASH,
        BACKSLASH,
        b'?' as u16,
        BACKSLASH,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        BACKSLASH,
    ];
    const STANDARD_PATH_BUDGET: usize = 248;

    if !path.is_absolute() {
        return path.to_path_buf();
    }

    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    if units.starts_with(&EXTENDED_PREFIX) || units.starts_with(&DEVICE_PREFIX) {
        let normalized: Vec<u16> = units
            .iter()
            .map(|&unit| if unit == SLASH { BACKSLASH } else { unit })
            .collect();
        return PathBuf::from(OsString::from_wide(&normalized));
    }
    if units.len().saturating_add(extra_units) < STANDARD_PATH_BUDGET {
        return path.to_path_buf();
    }
    // `Path::components` normalizes interior `.` away, but verbatim paths
    // disable that normalization, so inspect raw segments too.
    let has_dot_component = path
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
        || units
            .split(|&unit| unit == BACKSLASH || unit == SLASH)
            .any(|segment| matches!(segment, [0x2e] | [0x2e, 0x2e]));

    if has_dot_component {
        return path.to_path_buf();
    }

    let extended: Vec<u16> = match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(_) => {
                let mut out = Vec::with_capacity(EXTENDED_PREFIX.len() + units.len());
                out.extend_from_slice(&EXTENDED_PREFIX);
                out.extend(
                    units
                        .iter()
                        .map(|&unit| if unit == SLASH { BACKSLASH } else { unit }),
                );
                out
            }
            Prefix::UNC(_, _) => {
                let rest = units.get(2..).unwrap_or(units.as_slice());
                let mut out = Vec::with_capacity(UNC_EXTENDED_PREFIX.len() + rest.len());
                out.extend_from_slice(&UNC_EXTENDED_PREFIX);
                out.extend(
                    rest.iter()
                        .map(|&unit| if unit == SLASH { BACKSLASH } else { unit }),
                );
                out
            }
            _ => return path.to_path_buf(),
        },
        _ => return path.to_path_buf(),
    };
    PathBuf::from(OsString::from_wide(&extended))
}

/// Convert a long absolute Windows path to its extended-length spelling so
/// filesystem calls work even when Win32 long paths are not enabled globally.
#[cfg(windows)]
pub fn to_extended_length_path_if_needed(path: &Path) -> PathBuf {
    to_extended_length_path_if_needed_with_margin(path, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_default_and_constant_match_expectations() {
        assert_eq!(WINDOWS_MAX_PATH, 260);
        assert_eq!(
            NtfsPathPolicy::platform_default(),
            NtfsPathPolicy {
                protect_ntfs: cfg!(windows),
                longpaths: false,
                enforce_max_path: cfg!(windows),
            }
        );
    }

    #[tokio::test]
    async fn from_config_reads_case_insensitive_overrides() {
        use std::sync::Arc;

        use crate::internal::config::{CliConfigOverrides, with_cli_config_overrides};

        for (raw, expected) in [
            (["core.protectNTFS=YES", "core.longpaths=1"], (true, true)),
            (
                ["core.protectntfs=no", "CORE.LONGPATHS=off"],
                (false, false),
            ),
        ] {
            let overrides = Arc::new(CliConfigOverrides::parse_all(raw).expect("parse overrides"));
            let policy = with_cli_config_overrides(overrides, NtfsPathPolicy::from_config())
                .await
                .expect("load policy");
            assert_eq!((policy.protect_ntfs, policy.longpaths), expected);
            assert_eq!(policy.enforce_max_path, cfg!(windows));
        }
    }

    #[test]
    fn reserved_device_names_match_windows_rules() {
        for name in [
            "CON",
            "con.txt",
            "PRN",
            "AUX",
            "NUL",
            "nul.txt",
            "NUL.",
            "COM1",
            "com9.log",
            "COM\u{00b9}",
            "COM\u{00b2}.txt",
            "COM\u{00b3}",
            "LPT1",
            "lpt9",
            "LPT\u{00b9}",
            "LPT\u{00b2}.txt",
            "LPT\u{00b3}",
            "CON .txt",
            "NUL ",
        ] {
            assert!(
                is_windows_reserved_device_name(name),
                "expected reserved device name: {name:?}"
            );
        }
        for name in [
            "config.rs",
            "console",
            "COM0",
            "COM10",
            "LPT0",
            "LPT10",
            "NULL",
            "auxiliary",
            "",
        ] {
            assert!(
                !is_windows_reserved_device_name(name),
                "unexpected reserved device match: {name:?}"
            );
        }
    }

    #[test]
    fn ntfs_dotmeta_aliases_reject_vcs_metadata_short_names() {
        assert_eq!(&ntfs_83_hash_4hex(".gitmodules"), b"7eba");
        assert_eq!(&ntfs_83_hash_4hex(".gitattributes"), b"7d29");
        assert_eq!(&ntfs_83_hash_4hex(".libra"), b"cee5");

        for bad in [
            ".libra",
            ".LIBRA",
            ".libra.",
            ".libra ",
            ".libra::$INDEX_ALLOCATION",
            ".git",
            ".GIT",
            ".git.",
            ".git ",
            ".git:stream",
            "LIBRA~1",
            "LIBRA~2",
            "LIBRA~12",
            "LIBR~123",
            "L~999999",
            ".LIBRA~1",
            "LIBRA~1.BAK",
            "LICEE5~1",
            "LICEE~12",
            "LICE~123",
            "LIC~1234",
            "LI5094~1",
            "GIT~1",
            "G~999999",
            ".GIT~1",
            "GI2837~1",
            "GI283~12",
            "GI28~123",
            "GI2~1234",
            "git~12.txt",
            "git~1234",
            "GITMOD~1",
            "gitmo~12",
            "gitm~123",
            "GI7EBA~1",
            "gi7eb~12",
            "gi7e~123",
            "gi7~1234",
            "GITATT~1",
            "gitat~12",
            "gita~123",
            "GI7D29~1",
            "gi7d2~12",
            "gi7d~123",
            "GI7~1234",
            "GITIGN~1",
            "gitig~12",
            "giti~123",
            "GI250A~1",
            "GI250~12",
            "GI25~123",
            "GI2~1234",
        ] {
            assert!(
                is_ntfs_dotmeta_alias(bad),
                "expected NTFS metadata alias: {bad:?}"
            );
        }

        for safe in [
            ".gitignore",
            ".gitattributes",
            ".gitmodules",
            ".libraignore",
            "gitignore",
            "gitattributes",
            "gitmodules",
            ".github",
            "libra",
            "git",
            "libra.rs",
            "library.rs",
            "git_helper.rs",
            "lib~1.txt",
            "g~1.txt",
            "co~2.txt",
            "coffee~1.txt",
            "gibbed~1.txt",
            "giface~2",
            "lidded~1.md",
            "notes~1.txt",
            "foo~bar",
        ] {
            assert!(
                !is_ntfs_dotmeta_alias(safe),
                "false positive on safe name: {safe:?}"
            );
        }
    }

    #[test]
    fn validate_ntfs_path_enforces_component_rules() {
        for rejected in [
            "foo.",
            "foo ",
            "a:b",
            "C:/foo",
            "a<b>c",
            "a>b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            "a\u{0000}b",
            "a\u{001f}b",
            "a\u{007f}b",
            "a\tb",
            "CON",
            "nul.txt",
            "COM1",
            "LPT9",
            "dir/.libra",
            "dir/.git",
            "dir/LIBRA~1",
            "dir/GIT~1",
            "dir/GI7EBA~1",
            "dir/GITMOD~1",
        ] {
            assert!(
                validate_ntfs_path(rejected).is_err(),
                "expected invalid NTFS path: {rejected:?}"
            );
        }

        for allowed in [
            "",
            "config.rs",
            "console",
            "library.rs",
            "git_helper.rs",
            "lib~1.txt",
            "g~1.txt",
            "co~2.txt",
            ".gitignore",
            ".gitattributes",
            ".gitmodules",
            ".libraignore",
            "dir/foo.txt",
            "a/./b",
            "a/../b",
            "/dir/foo.txt",
        ] {
            assert!(
                validate_ntfs_path(allowed).is_ok(),
                "false positive on safe path: {allowed:?}"
            );
        }

        let violation = validate_ntfs_path("a:b").expect_err("colon must be rejected");
        assert!(!violation.is_long_path);
        assert_eq!(violation.path, "a:b");
        assert_eq!(
            violation.to_string(),
            format!("{}: {}", violation.path, violation.reason)
        );

        #[cfg(windows)]
        assert!(validate_ntfs_path(r"dir\file.txt").is_ok());
        #[cfg(not(windows))]
        assert!(validate_ntfs_path(r"dir\file.txt").is_err());
    }

    #[test]
    fn worktree_path_policy_enforces_max_path_and_config_overrides() {
        let workdir = Path::new("/repo");
        let base_policy = NtfsPathPolicy {
            protect_ntfs: true,
            longpaths: false,
            enforce_max_path: true,
        };
        let len_259 = "a".repeat(253);
        let len_260 = "a".repeat(254);

        assert!(validate_worktree_path(workdir, &len_259, &base_policy).is_ok());
        let violation =
            validate_worktree_path(workdir, &len_260, &base_policy).expect_err("260 must fail");
        assert!(violation.is_long_path);
        assert_eq!(violation.path, len_260);
        assert_eq!(
            violation.reason,
            "path length 260 exceeds Windows MAX_PATH (259 characters)"
        );

        let allow_long = NtfsPathPolicy {
            longpaths: true,
            ..base_policy
        };
        assert!(validate_worktree_path(workdir, &len_260, &allow_long).is_ok());

        let ntfs_off = NtfsPathPolicy {
            protect_ntfs: false,
            ..base_policy
        };
        assert!(validate_worktree_path(workdir, "a:b", &ntfs_off).is_ok());
        assert!(validate_worktree_path(workdir, "CON", &ntfs_off).is_ok());
        assert!(validate_worktree_path(workdir, &len_260, &ntfs_off).is_err());

        let no_length = NtfsPathPolicy {
            enforce_max_path: false,
            ..base_policy
        };
        assert!(validate_worktree_path(workdir, &len_260, &no_length).is_ok());

        let all_disabled = NtfsPathPolicy {
            protect_ntfs: false,
            longpaths: false,
            enforce_max_path: false,
        };
        assert!(validate_worktree_path(workdir, "a:b", &all_disabled).is_ok());
        assert!(validate_worktree_path(workdir, "CON", &all_disabled).is_ok());

        // longpaths only relaxes MAX_PATH; NTFS protection remains active.
        assert!(validate_worktree_path(workdir, "a:b", &allow_long).is_err());
        assert!(validate_worktree_path(workdir, "CON", &allow_long).is_err());

        // A trailing workdir separator does not add a second separator.
        let trailing = Path::new("/repo/");
        assert!(validate_worktree_path(trailing, &len_259, &base_policy).is_ok());
    }

    #[test]
    fn guard_paths_collect_capped_violations_and_actionable_hints() {
        let workdir = Path::new("/repo");
        let ntfs_policy = NtfsPathPolicy {
            protect_ntfs: true,
            longpaths: false,
            enforce_max_path: false,
        };
        let err = guard_worktree_paths_with_policy(workdir, &["a:b"], &ntfs_policy)
            .expect_err("NTFS violation must fail");
        assert_eq!(
            err.stable_code(),
            crate::utils::error::StableErrorCode::CliInvalidTarget
        );
        let hints = err
            .hints()
            .iter()
            .map(|hint| hint.as_str())
            .collect::<Vec<_>>();
        assert!(
            hints
                .iter()
                .any(|hint| hint.contains("core.protectNTFS=false"))
        );
        assert!(
            !hints
                .iter()
                .any(|hint| hint.contains("core.longpaths=true"))
        );

        let length_policy = NtfsPathPolicy {
            protect_ntfs: false,
            longpaths: false,
            enforce_max_path: true,
        };
        let long_path = "a".repeat(254);
        let err = guard_worktree_paths_with_policy(workdir, &[long_path.as_str()], &length_policy)
            .expect_err("long path must fail");
        let hints = err
            .hints()
            .iter()
            .map(|hint| hint.as_str())
            .collect::<Vec<_>>();
        assert!(
            hints
                .iter()
                .any(|hint| hint.contains("core.longpaths=true"))
        );
        assert!(
            !hints
                .iter()
                .any(|hint| hint.contains("core.protectNTFS=false"))
        );

        let both_policy = NtfsPathPolicy {
            protect_ntfs: true,
            longpaths: false,
            enforce_max_path: true,
        };
        let paths = [String::from("a:b"), long_path.clone()];
        let err = guard_worktree_paths_with_policy(workdir, &paths, &both_policy)
            .expect_err("both violation classes must fail");
        let hints = err
            .hints()
            .iter()
            .map(|hint| hint.as_str())
            .collect::<Vec<_>>();
        assert!(
            hints
                .iter()
                .any(|hint| hint.contains("core.protectNTFS=false"))
        );
        assert!(
            hints
                .iter()
                .any(|hint| hint.contains("core.longpaths=true"))
        );

        let too_many: Vec<String> = (0..12)
            .map(|index| format!("{}{index:02}", "a".repeat(252)))
            .collect();
        let err = guard_worktree_paths_with_policy(workdir, &too_many, &length_policy)
            .expect_err("too many violations must fail");
        let message = err.message();
        assert!(message.contains("12 unsafe worktree path(s)"));
        assert!(message.contains("... and 2 more"));
        assert_eq!(
            message
                .lines()
                .filter(|line| line.starts_with("  ") && !line.starts_with("  ..."))
                .count(),
            10
        );

        let disabled = NtfsPathPolicy {
            protect_ntfs: false,
            longpaths: false,
            enforce_max_path: false,
        };
        assert!(
            guard_worktree_paths_with_policy(workdir, &["a:b", long_path.as_str()], &disabled)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn guard_worktree_paths_empty_is_noop() {
        let empty: [&str; 0] = [];
        guard_worktree_paths(Path::new("/repo"), &empty)
            .await
            .expect("empty path list must be a no-op");
    }

    #[tokio::test]
    async fn guard_single_worktree_path_uses_active_config() {
        use std::sync::Arc;

        use crate::internal::config::{CliConfigOverrides, with_cli_config_overrides};

        let overrides = Arc::new(
            CliConfigOverrides::parse_all(["core.protectNTFS=true", "core.longpaths=false"])
                .expect("parse overrides"),
        );
        let err = with_cli_config_overrides(
            overrides,
            guard_single_worktree_path(Path::new("/repo"), "a:b"),
        )
        .await
        .expect_err("colon must be rejected");
        assert!(err.message().contains("contains ':'"));
        assert!(
            err.hints()
                .iter()
                .any(|hint| hint.as_str().contains("core.protectNTFS=false"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn extended_length_paths_are_added_only_when_needed() {
        use std::{os::windows::ffi::OsStrExt, path::PathBuf};

        let long_tail = "a".repeat(260);

        let short = PathBuf::from(r"C:\repo\file.txt");
        assert_eq!(to_extended_length_path_if_needed(&short), short);

        let relative = PathBuf::from(format!(r"repo\{long_tail}"));
        assert_eq!(to_extended_length_path_if_needed(&relative), relative);

        let drive = PathBuf::from(format!(r"C:\repo\{long_tail}"));
        assert_eq!(
            to_extended_length_path_if_needed(&drive),
            PathBuf::from(format!("\\\\?\\C:\\repo\\{long_tail}"))
        );

        let drive_forward = PathBuf::from(format!("C:/repo/{long_tail}"));
        assert_eq!(
            to_extended_length_path_if_needed(&drive_forward),
            PathBuf::from(format!("\\\\?\\C:\\repo\\{long_tail}"))
        );

        let unc = PathBuf::from(format!(r"\\server\share\{long_tail}"));
        assert_eq!(
            to_extended_length_path_if_needed(&unc),
            PathBuf::from(format!("\\\\?\\UNC\\server\\share\\{long_tail}"))
        );

        let unc_forward = PathBuf::from(format!("//server/share/{long_tail}"));
        assert_eq!(
            to_extended_length_path_if_needed(&unc_forward),
            PathBuf::from(format!("\\\\?\\UNC\\server\\share\\{long_tail}"))
        );

        let already_extended = PathBuf::from(format!(r"\\?\C:\repo\{long_tail}"));
        assert_eq!(
            to_extended_length_path_if_needed(&already_extended),
            PathBuf::from(format!(r"\\?\C:\repo\{long_tail}"))
        );

        let already_device = PathBuf::from(format!(r"\\.\C:\repo\{long_tail}"));
        assert_eq!(
            to_extended_length_path_if_needed(&already_device),
            PathBuf::from(format!(r"\\.\C:\repo\{long_tail}"))
        );

        let parent = PathBuf::from(format!(r"C:\repo\..\{long_tail}"));
        assert_eq!(
            to_extended_length_path_if_needed(&parent),
            PathBuf::from(format!(r"C:\repo\..\{long_tail}"))
        );

        let dot = PathBuf::from(format!(r"C:\repo\.\{long_tail}"));
        assert_eq!(
            to_extended_length_path_if_needed(&dot),
            PathBuf::from(format!(r"C:\repo\.\{long_tail}"))
        );

        let at_budget = PathBuf::from(format!(r"C:\{}", "a".repeat(245)));
        assert_eq!(at_budget.as_os_str().encode_wide().count(), 248);
        assert!(
            to_extended_length_path_if_needed(&at_budget)
                .to_string_lossy()
                .starts_with("\\\\?\\")
        );

        let below_budget = PathBuf::from(format!(r"C:\{}", "a".repeat(244)));
        assert_eq!(
            to_extended_length_path_if_needed(&below_budget),
            PathBuf::from(format!(r"C:\{}", "a".repeat(244)))
        );
    }
}

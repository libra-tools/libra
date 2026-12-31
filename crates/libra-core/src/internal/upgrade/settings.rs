//! `{LIBRA_HOME}/upgrade/settings.json` — the auto-upgrade mode and release
//! channel settings (plan-20260714 §A.3; plan-20261129 ADR-CH-04 / CH-03).
//!
//! The upgrade configuration is a reserved namespace stored in a standalone
//! JSON file, never in the SQLite/Redb `config_kv` table. Two read paths with
//! different failure contracts exist on purpose:
//!
//! - [`read_mode`] / [`read_channel`] / [`read_settings`] (strict) back the
//!   `libra config` surface: a missing file reads as default (`off` /
//!   `stable`), but a corrupt or unsupported file is a hard error the user
//!   must fix.
//! - [`effective_mode_for_upgrade`] / [`effective_channel_for_upgrade`]
//!   (lenient) back the auto-upgrade decision itself: any unknown or corrupt
//!   state degrades safely (`off` / `stable`) with a once-per-process warning,
//!   so a damaged settings file can never trigger an unintended upgrade or
//!   break unrelated commands.

use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use serde::{Deserialize, Serialize};

use super::home::{LibraHomeError, resolve_libra_home};

/// Supported config keys of the reserved `upgrade.*` namespace.
pub const UPGRADE_MODE_KEY: &str = "upgrade.mode";
pub const UPGRADE_CHANNEL_KEY: &str = "upgrade.channel";

/// Schema version this binary reads and writes.
pub const UPGRADE_SETTINGS_SCHEMA_VERSION: u64 = 1;

/// The auto-upgrade mode (`upgrade.mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpgradeMode {
    /// Check for and install official upgrades automatically.
    Auto,
    /// Never check for upgrades (the default).
    #[default]
    Off,
    /// Only upgrade when the user explicitly asks.
    Manual,
}

impl UpgradeMode {
    /// Parse a mode value, case-insensitively (§A.3). Only the exact three
    /// enum spellings are accepted — no whitespace normalization, so a padded
    /// CLI value or hand-edited `" auto "` on disk is an error, not `auto`.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "off" => Some(Self::Off),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }

    /// Canonical lowercase spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
            Self::Manual => "manual",
        }
    }
}

impl fmt::Display for UpgradeMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The official release channel (`upgrade.channel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpgradeChannel {
    /// Default SQLite release channel.
    #[default]
    Stable,
    /// Beta Redb release channel.
    Beta,
}

impl UpgradeChannel {
    /// Parse a channel value, case-insensitively. Only the exact two enum
    /// spellings (`"stable"` and `"beta"`) are accepted — no whitespace
    /// normalization, so padded or unknown values are rejected.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "stable" => Some(Self::Stable),
            "beta" => Some(Self::Beta),
            _ => None,
        }
    }

    /// Canonical lowercase spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }
}

impl fmt::Display for UpgradeChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parsed settings snapshot from `{LIBRA_HOME}/upgrade/settings.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpgradeSettings {
    pub mode: UpgradeMode,
    /// Explicit channel override stored on disk (`None` for legacy files or
    /// after `unset --global upgrade.channel`).
    pub channel: Option<UpgradeChannel>,
}

impl UpgradeSettings {
    /// Effective channel: explicit override if set, otherwise `Stable`.
    pub fn effective_channel(self) -> UpgradeChannel {
        self.channel.unwrap_or(UpgradeChannel::Stable)
    }
}

/// On-disk document shape. Unknown fields are ignored for forward
/// compatibility; an unknown `schema_version` is rejected instead, because it
/// may change the meaning of known fields. `mode` is required and non-null —
/// only a missing FILE reads as `off`; an existing file without a valid mode
/// is damaged state and must surface as an error, not silently as `off`.
/// `channel` is optional for backward compatibility with legacy files (absent
/// reads as `UpgradeChannel::Stable`), but if present it must be a valid
/// channel string (not `null` or unknown).
#[derive(Deserialize)]
struct SettingsDocument {
    #[serde(default = "default_schema_version")]
    schema_version: u64,
    mode: String,
    #[serde(default, deserialize_with = "deserialize_present_value")]
    channel: Option<serde_json::Value>,
}

fn deserialize_present_value<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

fn default_schema_version() -> u64 {
    UPGRADE_SETTINGS_SCHEMA_VERSION
}

/// Failures of the strict settings read/write paths.
#[derive(Debug, thiserror::Error)]
pub enum UpgradeSettingsError {
    /// The Libra home directory could not be determined.
    #[error(transparent)]
    Home(#[from] LibraHomeError),
    /// The settings file exists but could not be read.
    #[error("cannot read upgrade settings at {path}: {source}")]
    Unreadable {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The settings file is present but not usable by this binary.
    ///
    /// SQR-317: the Display is read-only guidance. It no longer recommends
    /// rewriting the file — an older writer may legitimately carry extensions
    /// this binary does not understand, so the original must be preserved and
    /// any recovery separately approved.
    #[error(
        "upgrade settings file {path} is invalid: {detail}; read-only guidance: keep this file \
         and the current install exactly as they are, confirm the original install and settings \
         source for the reserved upgrade.mode / upgrade.channel keys, then ask a trusted Libra \
         support channel for a separately approved recovery; do not rewrite, regenerate, or \
         delete the file to clear this error"
    )]
    Invalid { path: PathBuf, detail: String },
    /// The settings file could not be written.
    #[error("cannot write upgrade settings at {path}: {source}")]
    WriteFailed {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Path of the upgrade settings file: `{LIBRA_HOME}/upgrade/settings.json`.
pub fn settings_path() -> Result<PathBuf, UpgradeSettingsError> {
    Ok(resolve_libra_home()?.join("upgrade").join("settings.json"))
}

/// Strict read of the full settings document.
///
/// # Returns
/// - `Ok(None)` — the settings file does not exist.
/// - `Ok(Some(settings))` — the validated settings (`channel == None` when
///   omitted in legacy files or cleared via `unset`).
pub fn read_settings() -> Result<Option<UpgradeSettings>, UpgradeSettingsError> {
    let path = settings_path()?;
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(UpgradeSettingsError::Unreadable { path, source: err }),
    };
    let document: SettingsDocument =
        serde_json::from_slice(&bytes).map_err(|err| UpgradeSettingsError::Invalid {
            path: path.clone(),
            detail: format!("not valid JSON: {err}"),
        })?;
    if document.schema_version != UPGRADE_SETTINGS_SCHEMA_VERSION {
        return Err(UpgradeSettingsError::Invalid {
            path,
            detail: format!(
                "unsupported schema_version {} (this binary supports {})",
                document.schema_version, UPGRADE_SETTINGS_SCHEMA_VERSION
            ),
        });
    }
    let mode = UpgradeMode::parse(&document.mode).ok_or_else(|| UpgradeSettingsError::Invalid {
        path: path.clone(),
        detail: format!("mode '{}' is not one of auto, manual, off", document.mode),
    })?;
    let channel = match document.channel {
        None => None,
        Some(serde_json::Value::String(raw)) => match UpgradeChannel::parse(&raw) {
            Some(ch) => Some(ch),
            None => {
                return Err(UpgradeSettingsError::Invalid {
                    path,
                    detail: format!("channel '{}' is not one of stable, beta", raw),
                });
            }
        },
        Some(other) => {
            return Err(UpgradeSettingsError::Invalid {
                path,
                detail: format!("channel {} is not a valid channel string", other),
            });
        }
    };
    Ok(Some(UpgradeSettings { mode, channel }))
}

/// Strict read for `upgrade.mode` backing the `libra config` surface.
///
/// # Returns
/// - `Ok(None)` — the settings file does not exist (renders as `off`).
/// - `Ok(Some(mode))` — the stored mode.
///
/// # Errors
/// Any unreadable, non-JSON, unknown-schema, missing-mode or invalid-mode
/// file (§A.3: "文件损坏→get 错").
pub fn read_mode() -> Result<Option<UpgradeMode>, UpgradeSettingsError> {
    Ok(read_settings()?.map(|s| s.mode))
}

/// Strict read for `upgrade.channel` backing the `libra config` surface.
///
/// # Returns
/// - `Ok(None)` — the settings file does not exist.
/// - `Ok(Some(channel))` — the stored channel, or `UpgradeChannel::Stable`
///   when deserializing a legacy `settings.json` without a `channel` field.
pub fn read_channel() -> Result<Option<UpgradeChannel>, UpgradeSettingsError> {
    Ok(read_settings()?.map(UpgradeSettings::effective_channel))
}

/// Process-local mutex paired with a cross-process advisory file lock on
/// `{LIBRA_HOME}/upgrade/settings.json.lock` so concurrent `mode` and `channel`
/// read-modify-write updates cannot clobber each other.
static SETTINGS_WRITE_MUTEX: Mutex<()> = Mutex::new(());

/// Best-effort independent extraction of valid `mode` and `channel` fields from
/// an existing settings file. Used only inside locked read-modify-write paths
/// so repairing one corrupted field (e.g. `"channel": null`) preserves the
/// other valid field (e.g. `"mode": "auto"`) instead of resetting it.
fn read_existing_fields_best_effort(path: &Path) -> (Option<UpgradeMode>, Option<UpgradeChannel>) {
    let Ok(bytes) = fs::read(path) else {
        return (None, None);
    };
    let Ok(serde_json::Value::Object(map)) = serde_json::from_slice::<serde_json::Value>(&bytes)
    else {
        return (None, None);
    };
    if let Some(version) = map.get("schema_version")
        && version.as_u64() != Some(UPGRADE_SETTINGS_SCHEMA_VERSION)
    {
        return (None, None);
    }
    let mode = map
        .get("mode")
        .and_then(|v| v.as_str())
        .and_then(UpgradeMode::parse);
    let channel = map
        .get("channel")
        .and_then(|v| v.as_str())
        .and_then(UpgradeChannel::parse);
    (mode, channel)
}

fn mutate_settings<F>(update: F) -> Result<PathBuf, UpgradeSettingsError>
where
    F: FnOnce(Option<UpgradeMode>, Option<UpgradeChannel>) -> (UpgradeMode, Option<UpgradeChannel>),
{
    let path = settings_path()?;
    let parent = path.parent().ok_or_else(|| UpgradeSettingsError::Invalid {
        path: path.clone(),
        detail: "settings path has no parent directory".to_string(),
    })?;
    let write_failed = |err: io::Error| UpgradeSettingsError::WriteFailed {
        path: path.clone(),
        source: err,
    };
    crate::utils::atomic_write::ensure_dir_exists(parent, true).map_err(write_failed)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(write_failed)?;
    }

    let _guard = SETTINGS_WRITE_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let lock_path = parent.join("settings.json.lock");
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(write_failed)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600)).map_err(write_failed)?;
    }
    lock_file.lock().map_err(write_failed)?;

    let (existing_mode, existing_channel) = read_existing_fields_best_effort(&path);
    let (mode, channel) = update(existing_mode, existing_channel);

    let mut map = serde_json::Map::new();
    map.insert(
        "schema_version".to_string(),
        serde_json::json!(UPGRADE_SETTINGS_SCHEMA_VERSION),
    );
    map.insert("mode".to_string(), serde_json::json!(mode.as_str()));
    if let Some(ch) = channel {
        map.insert("channel".to_string(), serde_json::json!(ch.as_str()));
    }
    let document = serde_json::Value::Object(map);
    let mut bytes =
        serde_json::to_vec_pretty(&document).map_err(|err| UpgradeSettingsError::Invalid {
            path: path.clone(),
            detail: format!("cannot serialize settings: {err}"),
        })?;
    bytes.push(b'\n');
    crate::utils::atomic_write::write_atomic(&path, &bytes, true).map_err(write_failed)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(write_failed)?;
    }
    drop(lock_file);
    Ok(path)
}

/// Atomically persist `mode` (used by both `set` and `unset` — `unset` writes
/// `off` and keeps the file, §A.3), preserving any existing valid `channel`.
///
/// Creates `{LIBRA_HOME}/upgrade/` as needed. On Unix the directory is
/// `0700` and the file `0600`, matching the upgrade state-file permission
/// policy (§A.5).
///
/// # Returns
/// The settings file path.
pub fn write_mode(mode: UpgradeMode) -> Result<PathBuf, UpgradeSettingsError> {
    mutate_settings(|_, existing_channel| (mode, existing_channel))
}

/// Atomically persist `channel` while preserving any existing valid `mode`
/// (defaulting to [`UpgradeMode::Off`] if the settings file does not yet exist
/// or has no valid `mode`).
pub fn write_channel(channel: UpgradeChannel) -> Result<PathBuf, UpgradeSettingsError> {
    mutate_settings(|existing_mode, _| (existing_mode.unwrap_or(UpgradeMode::Off), Some(channel)))
}

/// Atomically remove the explicit `channel` override from `settings.json`
/// while preserving any existing valid `mode` (used by `unset --global
/// upgrade.channel`).
pub fn clear_channel() -> Result<PathBuf, UpgradeSettingsError> {
    mutate_settings(|existing_mode, _| (existing_mode.unwrap_or(UpgradeMode::Off), None))
}

/// Whether the lenient mode read already warned in this process (warn once, §A.3).
static LENIENT_READ_WARNED: AtomicBool = AtomicBool::new(false);

/// Whether the lenient channel read already warned in this process (warn once).
static LENIENT_CHANNEL_WARNED: AtomicBool = AtomicBool::new(false);

/// Test-only reset of the once-per-process warning latches.
#[cfg(test)]
pub(crate) fn reset_lenient_warning_for_tests() {
    LENIENT_READ_WARNED.store(false, Ordering::Relaxed);
    LENIENT_CHANNEL_WARNED.store(false, Ordering::Relaxed);
}

/// Lenient read for the auto-upgrade decision path itself.
///
/// Any failure (unresolvable home, unreadable or corrupt file) degrades to
/// [`UpgradeMode::Off`] with a once-per-process warning (§A.3: 升级路径未知/
/// 损坏均视 `off` 并 warning 一次) — a damaged settings file must never
/// trigger an upgrade or break the user's actual command.
pub fn effective_mode_for_upgrade() -> UpgradeMode {
    match read_mode() {
        Ok(Some(mode)) => mode,
        Ok(None) => UpgradeMode::Off,
        Err(err) => {
            if !LENIENT_READ_WARNED.swap(true, Ordering::Relaxed) {
                crate::utils::error::emit_warning(format!(
                    "auto-upgrade disabled (treating upgrade.mode as off): {err}"
                ));
            }
            UpgradeMode::Off
        }
    }
}

/// Lenient read for the effective upgrade channel.
///
/// Any failure (unresolvable home, unreadable or corrupt file) degrades to
/// [`UpgradeChannel::Stable`] with a once-per-process warning, so a damaged
/// settings file never silently switches a user to `beta` or breaks commands.
pub fn effective_channel_for_upgrade() -> UpgradeChannel {
    match read_channel() {
        Ok(Some(channel)) => channel,
        Ok(None) => UpgradeChannel::Stable,
        Err(err) => {
            if !LENIENT_CHANNEL_WARNED.swap(true, Ordering::Relaxed) {
                crate::utils::error::emit_warning(format!(
                    "upgrade channel settings invalid (treating upgrade.channel as stable): {err}"
                ));
            }
            UpgradeChannel::Stable
        }
    }
}

#[cfg(test)]
mod tests {
    use serial_test::serial;

    use super::*;
    use crate::utils::test::ScopedEnvVar;

    fn scoped_home() -> (tempfile::TempDir, ScopedEnvVar) {
        let dir = tempfile::tempdir().expect("test fixture operation should succeed");
        let env = ScopedEnvVar::set(super::super::home::LIBRA_HOME_ENV, dir.path());
        (dir, env)
    }

    #[test]
    fn invalid_error_display_is_actionable() {
        // Pin the user-facing Display: names the file and the read-only
        // guidance (SQR-317). The old "rewrite it with: libra config set …"
        // assertion is retired — an older writer may carry extensions this
        // binary does not understand, so the original must be preserved.
        let err = UpgradeSettingsError::Invalid {
            path: PathBuf::from("/x/upgrade/settings.json"),
            detail: "boom".to_string(),
        };
        let msg = err.to_string();
        assert!(msg.contains("/x/upgrade/settings.json"), "{msg}");
        assert!(msg.contains("boom"), "{msg}");
        assert!(msg.contains("read-only guidance:"), "{msg}");
        assert!(
            msg.contains("confirm the original install and settings source"),
            "{msg}"
        );
        assert!(
            msg.contains("separately approved recovery"),
            "the Display must point at a separately approved recovery: {msg}"
        );
        assert!(
            msg.contains("do not rewrite, regenerate, or delete the file"),
            "the Display must forbid rewriting the original: {msg}"
        );
        // No executable reinstall or overwrite step may be published here.
        for forbidden in [
            "rewrite it with",
            "libra config set --global upgrade.mode",
            "curl",
            "wget",
            "install.sh",
            "cargo build",
            "cargo install",
        ] {
            assert!(
                !msg.to_ascii_lowercase().contains(forbidden),
                "read-only guidance must not publish {forbidden:?}: {msg}"
            );
        }
    }

    #[test]
    fn parse_is_case_insensitive_and_rejects_unknown() {
        assert_eq!(UpgradeMode::parse("AUTO"), Some(UpgradeMode::Auto));
        assert_eq!(UpgradeMode::parse("Manual"), Some(UpgradeMode::Manual));
        assert_eq!(UpgradeMode::parse("off"), Some(UpgradeMode::Off));
        assert_eq!(UpgradeMode::parse("on"), None);
        assert_eq!(UpgradeMode::parse(""), None);
        // No whitespace normalization: padded values are invalid (§A.3).
        assert_eq!(UpgradeMode::parse(" auto "), None);
        assert_eq!(UpgradeMode::parse("auto\n"), None);
    }

    #[test]
    fn channel_parse_is_case_insensitive_and_rejects_whitespace_or_unknown() {
        assert_eq!(UPGRADE_CHANNEL_KEY, "upgrade.channel");
        assert_eq!(UpgradeChannel::default(), UpgradeChannel::Stable);
        assert_eq!(
            UpgradeChannel::parse("stable"),
            Some(UpgradeChannel::Stable)
        );
        assert_eq!(
            UpgradeChannel::parse("STABLE"),
            Some(UpgradeChannel::Stable)
        );
        assert_eq!(
            UpgradeChannel::parse("Stable"),
            Some(UpgradeChannel::Stable)
        );
        assert_eq!(UpgradeChannel::parse("beta"), Some(UpgradeChannel::Beta));
        assert_eq!(UpgradeChannel::parse("BETA"), Some(UpgradeChannel::Beta));
        assert_eq!(UpgradeChannel::parse("Beta"), Some(UpgradeChannel::Beta));
        assert_eq!(UpgradeChannel::parse(" stable"), None);
        assert_eq!(UpgradeChannel::parse("beta "), None);
        assert_eq!(UpgradeChannel::parse("beta\n"), None);
        assert_eq!(UpgradeChannel::parse("nightly"), None);
        assert_eq!(UpgradeChannel::parse("canary"), None);
        assert_eq!(UpgradeChannel::parse(""), None);
    }

    #[test]
    #[serial(env)]
    fn padded_on_disk_mode_is_rejected() {
        let (_dir, _env) = scoped_home();
        let path = settings_path().expect("test fixture operation should succeed");
        fs::create_dir_all(
            path.parent()
                .expect("test fixture operation should succeed"),
        )
        .expect("test fixture operation should succeed");
        fs::write(&path, br#"{ "schema_version": 1, "mode": " auto " }"#)
            .expect("test fixture operation should succeed");
        assert!(matches!(
            read_mode(),
            Err(UpgradeSettingsError::Invalid { .. })
        ));
    }

    #[test]
    #[serial(env, warning_tracker)]
    fn lenient_read_warns_exactly_once_per_process() {
        use crate::utils::output::{reset_warning_tracker, warning_was_emitted};
        let (_dir, _env) = scoped_home();
        let path = settings_path().expect("test fixture operation should succeed");
        fs::create_dir_all(
            path.parent()
                .expect("test fixture operation should succeed"),
        )
        .expect("test fixture operation should succeed");
        fs::write(&path, b"{ corrupt").expect("test fixture operation should succeed");

        reset_lenient_warning_for_tests();
        reset_warning_tracker();
        assert_eq!(effective_mode_for_upgrade(), UpgradeMode::Off);
        assert!(
            warning_was_emitted(),
            "first lenient read of corrupt settings must warn"
        );

        // The latch suppresses every subsequent warning in this process.
        reset_warning_tracker();
        assert_eq!(effective_mode_for_upgrade(), UpgradeMode::Off);
        assert!(
            !warning_was_emitted(),
            "second lenient read must not warn again"
        );
    }

    #[test]
    #[serial(env, warning_tracker)]
    fn lenient_channel_read_warns_once_and_falls_back_to_stable() {
        use crate::utils::output::{reset_warning_tracker, warning_was_emitted};
        let (_dir, _env) = scoped_home();
        let path = settings_path().expect("test fixture operation should succeed");
        fs::create_dir_all(
            path.parent()
                .expect("test fixture operation should succeed"),
        )
        .expect("test fixture operation should succeed");
        fs::write(
            &path,
            br#"{ "schema_version": 1, "mode": "auto", "channel": "nightly" }"#,
        )
        .expect("test fixture operation should succeed");

        reset_lenient_warning_for_tests();
        reset_warning_tracker();
        assert_eq!(effective_channel_for_upgrade(), UpgradeChannel::Stable);
        assert!(
            warning_was_emitted(),
            "first lenient channel read of corrupt settings must warn"
        );

        reset_warning_tracker();
        assert_eq!(effective_channel_for_upgrade(), UpgradeChannel::Stable);
        assert!(
            !warning_was_emitted(),
            "second lenient channel read must not warn again"
        );
    }

    #[test]
    #[serial(env)]
    fn missing_file_reads_as_none() {
        let (_dir, _env) = scoped_home();
        assert_eq!(
            read_mode().expect("test fixture operation should succeed"),
            None
        );
        assert_eq!(
            read_channel().expect("test fixture operation should succeed"),
            None
        );
        assert_eq!(effective_channel_for_upgrade(), UpgradeChannel::Stable);
    }

    #[test]
    #[serial(env)]
    fn legacy_settings_without_channel_reads_as_stable() {
        let (_dir, _env) = scoped_home();
        let path = settings_path().expect("test fixture operation should succeed");
        fs::create_dir_all(
            path.parent()
                .expect("test fixture operation should succeed"),
        )
        .expect("test fixture operation should succeed");
        fs::write(&path, br#"{ "schema_version": 1, "mode": "auto" }"#)
            .expect("test fixture operation should succeed");

        assert_eq!(
            read_channel().expect("test fixture operation should succeed"),
            Some(UpgradeChannel::Stable)
        );
        let settings = read_settings()
            .expect("test fixture operation should succeed")
            .expect("settings present");
        assert_eq!(settings.mode, UpgradeMode::Auto);
        assert_eq!(settings.channel, None);
        assert_eq!(settings.effective_channel(), UpgradeChannel::Stable);
    }

    #[test]
    #[serial(env)]
    fn write_channel_and_write_mode_preserve_each_other_atomically() {
        let (_dir, _env) = scoped_home();
        write_mode(UpgradeMode::Auto).expect("write_mode should succeed");
        write_channel(UpgradeChannel::Beta).expect("write_channel should succeed");

        assert_eq!(
            read_mode().expect("read_mode should succeed"),
            Some(UpgradeMode::Auto)
        );
        assert_eq!(
            read_channel().expect("read_channel should succeed"),
            Some(UpgradeChannel::Beta)
        );

        // Updating mode preserves channel.
        write_mode(UpgradeMode::Manual).expect("write_mode should succeed");
        assert_eq!(
            read_mode().expect("read_mode should succeed"),
            Some(UpgradeMode::Manual)
        );
        assert_eq!(
            read_channel().expect("read_channel should succeed"),
            Some(UpgradeChannel::Beta)
        );

        // Clearing channel preserves mode and reverts channel to Stable.
        clear_channel().expect("clear_channel should succeed");
        assert_eq!(
            read_mode().expect("read_mode should succeed"),
            Some(UpgradeMode::Manual)
        );
        let settings = read_settings()
            .expect("read_settings should succeed")
            .expect("settings present");
        assert_eq!(settings.channel, None);
        assert_eq!(settings.effective_channel(), UpgradeChannel::Stable);
    }

    #[test]
    #[serial(env)]
    fn partial_corruption_repair_preserves_other_valid_field() {
        let (_dir, _env) = scoped_home();
        let path = settings_path().expect("test fixture operation should succeed");
        fs::create_dir_all(
            path.parent()
                .expect("test fixture operation should succeed"),
        )
        .expect("test fixture operation should succeed");

        // Repairing null/invalid channel must NOT reset a valid `mode: auto` to `off`.
        fs::write(
            &path,
            br#"{ "schema_version": 1, "mode": "auto", "channel": null }"#,
        )
        .expect("write fixture");
        write_channel(UpgradeChannel::Beta).expect("write_channel should repair");
        assert_eq!(read_mode().expect("read_mode"), Some(UpgradeMode::Auto));
        assert_eq!(
            read_channel().expect("read_channel"),
            Some(UpgradeChannel::Beta)
        );

        // Repairing invalid mode must NOT drop a valid `channel: beta`.
        fs::write(
            &path,
            br#"{ "schema_version": 1, "mode": "broken", "channel": "beta" }"#,
        )
        .expect("write fixture");
        write_mode(UpgradeMode::Manual).expect("write_mode should repair");
        assert_eq!(read_mode().expect("read_mode"), Some(UpgradeMode::Manual));
        assert_eq!(
            read_channel().expect("read_channel"),
            Some(UpgradeChannel::Beta)
        );
    }

    #[test]
    #[serial(env)]
    fn concurrent_mode_and_channel_writes_do_not_clobber_each_other() {
        let (_dir, _env) = scoped_home();
        write_mode(UpgradeMode::Off).expect("seed settings");

        let t1 = std::thread::spawn(|| {
            for _ in 0..20 {
                write_mode(UpgradeMode::Auto).expect("concurrent write_mode");
            }
        });
        let t2 = std::thread::spawn(|| {
            for _ in 0..20 {
                write_channel(UpgradeChannel::Beta).expect("concurrent write_channel");
            }
        });
        t1.join().expect("mode thread");
        t2.join().expect("channel thread");

        assert_eq!(read_mode().expect("read_mode"), Some(UpgradeMode::Auto));
        assert_eq!(
            read_channel().expect("read_channel"),
            Some(UpgradeChannel::Beta)
        );
    }

    #[test]
    #[serial(env)]
    fn invalid_or_null_channel_on_disk_is_strict_error() {
        let (_dir, _env) = scoped_home();
        let path = settings_path().expect("test fixture operation should succeed");
        fs::create_dir_all(
            path.parent()
                .expect("test fixture operation should succeed"),
        )
        .expect("test fixture operation should succeed");

        for body in [
            br#"{ "schema_version": 1, "mode": "auto", "channel": null }"#.as_slice(),
            br#"{ "schema_version": 1, "mode": "auto", "channel": " beta " }"#.as_slice(),
            br#"{ "schema_version": 1, "mode": "auto", "channel": "nightly" }"#.as_slice(),
            br#"{ "schema_version": 1, "mode": "auto", "channel": 42 }"#.as_slice(),
        ] {
            fs::write(&path, body).expect("test fixture operation should succeed");
            assert!(
                matches!(read_channel(), Err(UpgradeSettingsError::Invalid { .. })),
                "body {:?} must be a strict error",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    #[serial(env)]
    fn write_then_read_roundtrips_and_keeps_file_on_off() {
        let (_dir, _env) = scoped_home();
        let path = write_mode(UpgradeMode::Auto).expect("test fixture operation should succeed");
        assert_eq!(
            read_mode().expect("test fixture operation should succeed"),
            Some(UpgradeMode::Auto)
        );
        // `unset` semantics: write off, keep the file.
        write_mode(UpgradeMode::Off).expect("test fixture operation should succeed");
        assert!(path.exists(), "unset must keep the settings file");
        assert_eq!(
            read_mode().expect("test fixture operation should succeed"),
            Some(UpgradeMode::Off)
        );
    }

    #[test]
    #[serial(env)]
    #[cfg(unix)]
    fn written_file_and_dir_have_private_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, _env) = scoped_home();
        let path = write_mode(UpgradeMode::Manual).expect("test fixture operation should succeed");
        let file_mode = fs::metadata(&path)
            .expect("test fixture operation should succeed")
            .permissions()
            .mode()
            & 0o777;
        let dir_mode = fs::metadata(
            path.parent()
                .expect("test fixture operation should succeed"),
        )
        .expect("test fixture operation should succeed")
        .permissions()
        .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
    }

    #[test]
    #[serial(env)]
    fn corrupt_json_is_a_strict_error_but_lenient_off() {
        let (_dir, _env) = scoped_home();
        let path = settings_path().expect("test fixture operation should succeed");
        fs::create_dir_all(
            path.parent()
                .expect("test fixture operation should succeed"),
        )
        .expect("test fixture operation should succeed");
        fs::write(&path, b"{ not json").expect("test fixture operation should succeed");
        assert!(matches!(
            read_mode(),
            Err(UpgradeSettingsError::Invalid { .. })
        ));
        assert_eq!(effective_mode_for_upgrade(), UpgradeMode::Off);
    }

    #[test]
    #[serial(env)]
    fn invalid_mode_value_is_a_strict_error() {
        let (_dir, _env) = scoped_home();
        let path = settings_path().expect("test fixture operation should succeed");
        fs::create_dir_all(
            path.parent()
                .expect("test fixture operation should succeed"),
        )
        .expect("test fixture operation should succeed");
        fs::write(&path, br#"{ "schema_version": 1, "mode": "sometimes" }"#)
            .expect("test fixture operation should succeed");
        assert!(matches!(
            read_mode(),
            Err(UpgradeSettingsError::Invalid { .. })
        ));
    }

    #[test]
    #[serial(env)]
    fn newer_schema_version_is_rejected() {
        let (_dir, _env) = scoped_home();
        let path = settings_path().expect("test fixture operation should succeed");
        fs::create_dir_all(
            path.parent()
                .expect("test fixture operation should succeed"),
        )
        .expect("test fixture operation should succeed");
        fs::write(&path, br#"{ "schema_version": 2, "mode": "auto" }"#)
            .expect("test fixture operation should succeed");
        assert!(matches!(
            read_mode(),
            Err(UpgradeSettingsError::Invalid { .. })
        ));
    }

    #[test]
    #[serial(env)]
    fn missing_or_null_mode_field_is_damaged_state() {
        let (_dir, _env) = scoped_home();
        let path = settings_path().expect("test fixture operation should succeed");
        fs::create_dir_all(
            path.parent()
                .expect("test fixture operation should succeed"),
        )
        .expect("test fixture operation should succeed");
        // An existing file must carry a valid mode: missing/null must NOT be
        // conflated with an explicit `off`.
        for body in [
            br#"{}"#.as_slice(),
            br#"{ "schema_version": 1 }"#.as_slice(),
            br#"{ "schema_version": 1, "mode": null }"#.as_slice(),
        ] {
            fs::write(&path, body).expect("test fixture operation should succeed");
            assert!(
                matches!(read_mode(), Err(UpgradeSettingsError::Invalid { .. })),
                "body {:?} must be a strict error",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    #[serial(env)]
    fn unknown_fields_are_ignored() {
        let (_dir, _env) = scoped_home();
        let path = settings_path().expect("test fixture operation should succeed");
        fs::create_dir_all(
            path.parent()
                .expect("test fixture operation should succeed"),
        )
        .expect("test fixture operation should succeed");
        fs::write(
            &path,
            br#"{ "schema_version": 1, "mode": "manual", "future_field": true }"#,
        )
        .expect("test fixture operation should succeed");
        assert_eq!(
            read_mode().expect("test fixture operation should succeed"),
            Some(UpgradeMode::Manual)
        );
    }
}

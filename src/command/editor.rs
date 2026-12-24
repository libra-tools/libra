//! Shared "open `$EDITOR` on a scratch file" helper.
//!
//! Used by `commit -e` / bare `commit`. Editor resolution follows Git
//! precedence: `$GIT_EDITOR` → `core.editor` → `$VISUAL` → `$EDITOR`. Sequence
//! editors (`resolve_sequence_editor`) insert `$GIT_SEQUENCE_EDITOR` and
//! `sequence.editor` ahead of that chain (ADR-HF-19). An *explicitly
//! configured* editor runs even without a TTY (so scripted editors work in
//! tests and automation); the implicit `vi` fallback is the caller's
//! responsibility and should only be used on an interactive terminal.

use std::path::Path;

use crate::internal::config::ConfigKv;

/// Failure to launch the configured editor or read back its result.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EditorError {
    #[error("failed to write the editor buffer {path}: {detail}")]
    WriteBuffer { path: String, detail: String },
    #[error("failed to read the edited buffer: {detail}")]
    ReadBuffer { detail: String },
    #[error("failed to launch editor '{editor}': {detail}")]
    Launch { editor: String, detail: String },
    #[error("editor '{editor}' exited abnormally; edit aborted")]
    Aborted { editor: String },
}

/// Resolve an *explicitly configured* editor command, mirroring Git precedence:
/// `$GIT_EDITOR` → `core.editor` → `$VISUAL` → `$EDITOR`. Returns `None` when
/// none is configured (the caller decides whether to fall back to `vi`, which
/// only makes sense on an interactive terminal).
pub(crate) async fn resolve_editor() -> Option<String> {
    if let Ok(value) = std::env::var("GIT_EDITOR")
        && !value.trim().is_empty()
    {
        return Some(value);
    }
    if let Ok(Some(entry)) = ConfigKv::get("core.editor").await
        && !entry.value.trim().is_empty()
    {
        return Some(entry.value);
    }
    for var in ["VISUAL", "EDITOR"] {
        if let Ok(value) = std::env::var(var)
            && !value.trim().is_empty()
        {
            return Some(value);
        }
    }
    None
}

/// First non-empty value in Git sequence-editor order (M-TODO T6):
/// `$GIT_SEQUENCE_EDITOR` → `sequence.editor` → `$GIT_EDITOR` →
/// `core.editor` → `$VISUAL` → `$EDITOR`.
pub(crate) fn pick_sequence_editor(
    git_sequence_editor: Option<&str>,
    sequence_editor: Option<&str>,
    git_editor: Option<&str>,
    core_editor: Option<&str>,
    visual: Option<&str>,
    editor: Option<&str>,
) -> Option<String> {
    for value in [
        git_sequence_editor,
        sequence_editor,
        git_editor,
        core_editor,
        visual,
        editor,
    ] {
        if let Some(value) = value
            && !value.trim().is_empty()
        {
            return Some(value.to_string());
        }
    }
    None
}

fn nonempty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

async fn config_value(key: &str) -> Option<String> {
    ConfigKv::get_best_effort(key)
        .await
        .ok()
        .flatten()
        .map(|entry| entry.value)
        .filter(|value| !value.trim().is_empty())
}

/// Resolve the sequence editor for `rebase -i` (ADR-HF-19 §4).
pub(crate) async fn resolve_sequence_editor() -> Option<String> {
    pick_sequence_editor(
        nonempty_env("GIT_SEQUENCE_EDITOR").as_deref(),
        config_value("sequence.editor").await.as_deref(),
        nonempty_env("GIT_EDITOR").as_deref(),
        config_value("core.editor").await.as_deref(),
        nonempty_env("VISUAL").as_deref(),
        nonempty_env("EDITOR").as_deref(),
    )
}

/// Optional launch controls for [`edit_message_with_options`].
#[derive(Debug, Default, Clone)]
pub(crate) struct EditorLaunchOptions {
    /// Redirect child stdout and stderr to null so noisy editors cannot corrupt
    /// `--json` / `--machine` structured envelopes.
    pub suppress_output: bool,
    /// Environment variables injected only into the spawned editor subprocess.
    pub extra_env: Vec<(String, String)>,
}

/// Write `initial` to `path`, open `editor` on it, and return the edited
/// contents.
///
/// `abort_on_failure` selects the failure semantics:
/// - `true` (commit): a non-zero / unspawnable editor is an [`EditorError`].
/// - `false` (degrade): the original `initial` is returned unchanged on failure.
pub(crate) async fn edit_message(
    path: &Path,
    initial: &str,
    editor: &str,
    abort_on_failure: bool,
) -> Result<String, EditorError> {
    edit_message_with_options(
        path,
        initial,
        editor,
        abort_on_failure,
        &EditorLaunchOptions::default(),
    )
    .await
}

/// Variant of [`edit_message`] accepting [`EditorLaunchOptions`].
pub(crate) async fn edit_message_with_options(
    path: &Path,
    initial: &str,
    editor: &str,
    abort_on_failure: bool,
    options: &EditorLaunchOptions,
) -> Result<String, EditorError> {
    std::fs::write(path, initial).map_err(|error| EditorError::WriteBuffer {
        path: path.display().to_string(),
        detail: error.to_string(),
    })?;
    let mut cmd = libra_core::utils::shell_cmd::build_shell_command(
        editor,
        &[path.as_os_str().to_os_string()],
    )
    .map_err(|error| EditorError::Launch {
        editor: editor.to_string(),
        detail: error.to_string(),
    })?;
    if options.suppress_output {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(0x0800_0000);
        }
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
    }
    for (key, value) in &options.extra_env {
        cmd.env(key, value);
    }
    match cmd.status() {
        Ok(code) if code.success() => std::fs::read_to_string(path)
            .map(|text| libra_core::utils::util::strip_utf8_bom_str(&text).to_string())
            .map_err(|error| EditorError::ReadBuffer {
                detail: error.to_string(),
            }),
        Err(error) if abort_on_failure => Err(EditorError::Launch {
            editor: editor.to_string(),
            detail: error.to_string(),
        }),
        _ if abort_on_failure => Err(EditorError::Aborted {
            editor: editor.to_string(),
        }),
        _ => Ok(initial.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::pick_sequence_editor;

    #[test]
    fn editor_buffer_strips_one_leading_bom() {
        assert_eq!(
            libra_core::utils::util::strip_utf8_bom_str("\u{feff}message\r\n"),
            "message\r\n"
        );
    }

    #[test]
    fn sequence_editor_precedence() {
        assert_eq!(
            pick_sequence_editor(
                Some("seq-env"),
                Some("seq-cfg"),
                Some("git-ed"),
                Some("core-ed"),
                Some("visual"),
                Some("editor"),
            )
            .as_deref(),
            Some("seq-env")
        );
        assert_eq!(
            pick_sequence_editor(
                None,
                Some("seq-cfg"),
                Some("git-ed"),
                Some("core-ed"),
                Some("visual"),
                Some("editor"),
            )
            .as_deref(),
            Some("seq-cfg")
        );
        assert_eq!(
            pick_sequence_editor(
                None,
                None,
                Some("git-ed"),
                Some("core-ed"),
                Some("visual"),
                Some("editor"),
            )
            .as_deref(),
            Some("git-ed")
        );
        assert_eq!(
            pick_sequence_editor(
                None,
                None,
                None,
                Some("core-ed"),
                Some("visual"),
                Some("editor"),
            )
            .as_deref(),
            Some("core-ed")
        );
        assert_eq!(
            pick_sequence_editor(None, None, None, None, Some("visual"), Some("editor"),)
                .as_deref(),
            Some("visual")
        );
        assert_eq!(
            pick_sequence_editor(None, None, None, None, None, Some("editor"),).as_deref(),
            Some("editor")
        );
        assert_eq!(
            pick_sequence_editor(Some("   "), None, None, None, None, Some("editor"),).as_deref(),
            Some("editor")
        );
        assert_eq!(
            pick_sequence_editor(None, None, None, None, None, None),
            None
        );
    }
}

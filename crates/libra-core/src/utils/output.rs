//! Global output configuration for the Libra CLI.
//!
//! This module resolves the raw global CLI flags (`--json`, `--machine`,
//! `--color`, `--quiet`, `--no-pager`, `--progress`, `--exit-code-on-warning`)
//! into a single [`OutputConfig`] that every command handler receives.
//!
//! The design ensures that all commands share the same output-control surface
//! without duplicating flag definitions in per-command `Args` structs.

use std::{
    env,
    io::{self, IsTerminal, Write},
    sync::atomic::{AtomicBool, Ordering},
};

use indicatif::{ProgressBar, ProgressStyle};
use serde::Serialize;

use crate::utils::{
    error::{CliError, CliResult, StableErrorCode, is_broken_pipe_io_error},
    json::normalize_json_value,
};

// ---------------------------------------------------------------------------
// Enums
// ---------------------------------------------------------------------------

/// JSON output layout selected by `--json[=FORMAT]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonFormat {
    /// Pretty-printed JSON (the default when `--json` is passed without a value).
    Pretty,
    /// Single-line compact JSON.
    Compact,
    /// Newline-delimited JSON — one JSON object per line.
    Ndjson,
}

/// Terminal color policy resolved from `--color`, `--no-color`, `NO_COLOR`,
/// and `TERM=dumb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorChoice {
    /// Let the `colored` crate auto-detect based on TTY.
    Auto,
    /// Never emit ANSI color codes.
    Never,
    /// Always emit ANSI color codes, even when piped.
    Always,
}

/// Progress reporting mode resolved from `--progress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressMode {
    /// Emit NDJSON progress events to stderr.
    Json,
    /// Human-friendly `indicatif` progress bar on stderr.
    Text,
    /// Suppress all progress output.
    None,
}

/// Raw progress preference requested by the caller before auto-resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressPreference {
    /// Resolve progress based on output mode and stderr TTY status.
    Auto,
    /// Request NDJSON progress events.
    Json,
    /// Request human-readable progress output.
    Text,
    /// Request no progress output.
    None,
}

// ---------------------------------------------------------------------------
// OutputConfig
// ---------------------------------------------------------------------------

/// Resolved output configuration, passed to every command handler.
///
/// Constructed once in `parse_async()` from the global CLI flags and
/// environment variables, then threaded through to each command's
/// `execute_safe(args, &output)`.
#[derive(Debug, Clone)]
pub struct OutputConfig {
    /// `Some(format)` when JSON output was requested; `None` for human mode.
    pub json_format: Option<JsonFormat>,
    /// Resolved color policy.
    pub color: ColorChoice,
    /// Whether a pager is allowed (false when `--no-pager` or `--machine`).
    pub pager: bool,
    /// Suppress standard stdout output (keep warnings/errors on stderr).
    pub quiet: bool,
    /// Return exit code 9 when any warning is emitted.
    pub exit_code_on_warning: bool,
    /// How to report progress for long-running operations.
    pub progress: ProgressMode,
    /// Original progress preference before [`ProgressMode`] auto-resolution.
    pub progress_preference: ProgressPreference,
}

fn write_json_command_envelope<W: Write, T: Serialize>(
    writer: &mut W,
    command: &str,
    data: &T,
    format: JsonFormat,
) -> io::Result<()> {
    let data = serde_json::to_value(data).map_err(io::Error::other)?;
    let envelope = normalize_json_value(serde_json::json!({
        "ok": true,
        "command": command,
        "exit_code": 0,
        "data": data,
    }));
    match format {
        JsonFormat::Pretty => serde_json::to_writer_pretty(&mut *writer, &envelope)?,
        JsonFormat::Compact | JsonFormat::Ndjson => serde_json::to_writer(&mut *writer, &envelope)?,
    }
    writeln!(writer)
}

/// Convert stdout write failures into CLI errors. BrokenPipe is not an error for
/// Unix pipelines: it means the downstream consumer intentionally stopped early.
pub fn stdout_write_error(action: &str, error: io::Error) -> CliError {
    if is_broken_pipe_io_error(&error) {
        return CliError::silent_exit(0);
    }
    CliError::fatal(format!("failed to {action}: {error}"))
        .with_stable_code(StableErrorCode::IoWriteFailed)
}

fn stdout_json_error(action: &str, error: serde_json::Error) -> CliError {
    if error.io_error_kind() == Some(io::ErrorKind::BrokenPipe)
        || crate::utils::error::message_indicates_broken_pipe(&error.to_string())
    {
        return CliError::silent_exit(0);
    }
    CliError::internal(format!("failed to {action}: {error}"))
}

impl Default for OutputConfig {
    /// The default matches pre-existing behavior: human output, auto color,
    /// pager allowed, not quiet, no warning exit, text progress when TTY.
    fn default() -> Self {
        Self {
            json_format: None,
            color: ColorChoice::Auto,
            pager: true,
            quiet: false,
            exit_code_on_warning: false,
            progress: ProgressMode::Text,
            progress_preference: ProgressPreference::Auto,
        }
    }
}

impl OutputConfig {
    /// Resolve raw CLI flag values into a normalized [`OutputConfig`].
    ///
    /// The `color_raw` and `progress_raw` parameters are the string values
    /// of `--color` and `--progress` (e.g. `"auto"`, `"never"`, `"json"`).
    /// `--no-color` is normalized by the CLI parser to `color_raw = "never"`.
    #[allow(clippy::fn_params_excessive_bools)]
    pub fn resolve(
        json: Option<&str>,
        machine: bool,
        no_pager: bool,
        color_raw: &str,
        quiet: bool,
        exit_code_on_warning: bool,
        progress_raw: &str,
    ) -> Self {
        // --machine implies --json=ndjson --no-pager --color=never --quiet
        let json_format = if machine {
            Some(JsonFormat::Ndjson)
        } else {
            json.map(|s| match s {
                "compact" => JsonFormat::Compact,
                "ndjson" => JsonFormat::Ndjson,
                _ => JsonFormat::Pretty,
            })
        };

        let quiet = quiet || machine;
        let pager = !no_pager && !machine && json_format.is_none();

        // Color: --machine and --no-color force never; otherwise parse the flag.
        // NO_COLOR or TERM=dumb force Never only while color remains auto.
        let explicit_color = if machine {
            ColorChoice::Never
        } else {
            match color_raw {
                "never" => ColorChoice::Never,
                "always" => ColorChoice::Always,
                _ => ColorChoice::Auto,
            }
        };

        let auto_color_disabled =
            env::var_os("NO_COLOR").is_some() || matches!(env::var("TERM").as_deref(), Ok("dumb"));
        let color = if explicit_color == ColorChoice::Auto && auto_color_disabled {
            ColorChoice::Never
        } else {
            explicit_color
        };

        // Progress: resolve "auto" based on context.
        let progress_preference = match progress_raw {
            "json" => ProgressPreference::Json,
            "text" => ProgressPreference::Text,
            "none" => ProgressPreference::None,
            _ => ProgressPreference::Auto,
        };

        let progress = if machine {
            ProgressMode::None
        } else {
            match progress_raw {
                "json" => ProgressMode::Json,
                "text" => ProgressMode::Text,
                "none" => ProgressMode::None,
                // "auto"
                _ => {
                    if json_format.is_some() {
                        ProgressMode::Json
                    } else if quiet {
                        ProgressMode::None
                    } else if io::stderr().is_terminal() {
                        ProgressMode::Text
                    } else {
                        ProgressMode::None
                    }
                }
            }
        };

        set_global_progress(progress);
        Self {
            json_format,
            color,
            pager,
            quiet,
            exit_code_on_warning,
            progress,
            progress_preference,
        }
    }

    /// Best-effort resolution of global output flags directly from argv.
    ///
    /// This is used during startup parse failures, before clap has produced a
    /// fully typed `Cli`, so error rendering still follows the same precedence
    /// rules as successful command execution.
    ///
    /// Accepts raw `OsString` (or `String`/`&str`) slices without dropping
    /// non-UTF-8 tokens first, so positional operand boundaries for root
    /// options like `-c <key>=<value>` remain exact even when an operand
    /// contains invalid UTF-8 bytes.
    pub fn resolve_from_argv<S: AsRef<std::ffi::OsStr>>(argv: &[S]) -> Self {
        let mut json: Option<String> = None;
        let mut machine = false;
        let mut no_pager = false;
        let mut no_color = false;
        let mut color = String::from("auto");
        let mut quiet = false;
        let mut exit_code_on_warning = false;
        let mut progress = String::from("auto");

        let mut in_update_index = false;
        let mut saw_subcommand = false;

        let mut args = argv.iter().enumerate().peekable();
        while let Some((idx, raw)) = args.next() {
            let raw = raw.as_ref();
            let bytes = raw.as_encoded_bytes();
            if idx == 0 && bytes.first() != Some(&b'-') {
                continue;
            }

            let Some(arg) = raw.to_str() else {
                if !saw_subcommand {
                    if let Some(rest) = bytes.strip_prefix(b"--") {
                        let _ = rest;
                        continue;
                    }
                    if bytes.len() > 2 && bytes[0] == b'-' {
                        let mut pending_json = false;
                        let mut pending_quiet = false;
                        let mut matched_joined_value = false;
                        for &b in &bytes[1..] {
                            match b {
                                b'q' => pending_quiet = true,
                                b'J' => pending_json = true,
                                b'c' | b'C' => {
                                    matched_joined_value = true;
                                    break;
                                }
                                _ => break,
                            }
                        }
                        if matched_joined_value {
                            if pending_json {
                                json = Some(String::from("pretty"));
                            }
                            if pending_quiet {
                                quiet = true;
                            }
                            continue;
                        }
                    }
                    if bytes.first() != Some(&b'-') {
                        saw_subcommand = true;
                    }
                }
                continue;
            };

            if arg == "--" || arg == "--end-of-options" {
                break;
            }
            if in_update_index {
                if arg == "--again" || arg.starts_with("--again=") {
                    break;
                }
                if arg == "--cacheinfo" || arg == "--index-file" {
                    let _ = args.next();
                    continue;
                }
            }
            if !saw_subcommand {
                if arg == "-c" || arg == "-C" || arg == "--git-dir" || arg == "--work-tree" {
                    let _ = args.next();
                    continue;
                }
                if (arg.starts_with("-c") || arg.starts_with("-C")) && arg.len() > 2 {
                    continue;
                }
                if arg.starts_with("--git-dir=") || arg.starts_with("--work-tree=") {
                    continue;
                }
                if arg.starts_with('-')
                    && !arg.starts_with("--")
                    && !arg.starts_with("-J=")
                    && arg.len() > 2
                {
                    let short_flags = &arg[1..];
                    let mut pending_json = false;
                    let mut pending_quiet = false;
                    let mut cluster_consumes_next: Option<bool> = None;
                    let mut valid_prefix = true;
                    for (offset, ch) in short_flags.char_indices() {
                        match ch {
                            'q' => pending_quiet = true,
                            'J' => pending_json = true,
                            'c' | 'C' => {
                                let rest = &short_flags[offset + ch.len_utf8()..];
                                cluster_consumes_next = Some(rest.is_empty());
                                break;
                            }
                            _ => {
                                valid_prefix = false;
                                break;
                            }
                        }
                    }
                    if valid_prefix && let Some(consumes_next) = cluster_consumes_next {
                        if pending_json {
                            json = Some(String::from("pretty"));
                        }
                        if pending_quiet {
                            quiet = true;
                        }
                        if consumes_next {
                            let _ = args.next();
                        }
                        continue;
                    }
                }
            }
            if let Some(value) = arg.strip_prefix("-J=") {
                json = Some(value.to_string());
                continue;
            }
            if let Some(value) = arg.strip_prefix("--json=") {
                json = Some(value.to_string());
                continue;
            }
            if let Some(value) = arg.strip_prefix("--color=") {
                color = value.to_string();
                continue;
            }
            if let Some(value) = arg.strip_prefix("--progress=") {
                progress = value.to_string();
                continue;
            }
            if arg == "--no-color" {
                no_color = true;
                continue;
            }
            if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 2 {
                let short_flags = &arg[1..];
                if short_flags.chars().all(|flag| matches!(flag, 'J' | 'q')) {
                    for flag in short_flags.chars() {
                        match flag {
                            'J' => json = Some(String::from("pretty")),
                            'q' => quiet = true,
                            _ => {}
                        }
                    }
                    continue;
                }
            }

            match arg {
                "--json" | "-J" => json = Some(String::from("pretty")),
                "--machine" => machine = true,
                "--no-pager" => no_pager = true,
                "--no-color" => no_color = true,
                "--quiet" | "-q" => quiet = true,
                "--exit-code-on-warning" => exit_code_on_warning = true,
                "--color" => color = String::from("always"),
                "--progress" => {
                    let next_is_mode = args.peek().is_some_and(|(_, next)| {
                        let next_os = next.as_ref();
                        match next_os.to_str() {
                            Some(v) => v != "clone" && !v.starts_with('-'),
                            None => next_os.as_encoded_bytes().first() != Some(&b'-'),
                        }
                    });
                    if next_is_mode
                        && let Some((_, value)) = args.next()
                        && let Some(text) = value.as_ref().to_str()
                    {
                        progress = text.to_string();
                    }
                }
                "--max-connections" | "--namespace" => {
                    let _ = args.next();
                }
                _ => {
                    if !saw_subcommand && !arg.starts_with('-') {
                        saw_subcommand = true;
                        if arg == "update-index" {
                            in_update_index = true;
                        }
                    }
                }
            }
        }

        let color_raw = if no_color { "never" } else { &color };
        Self::resolve(
            json.as_deref(),
            machine,
            no_pager,
            color_raw,
            quiet,
            exit_code_on_warning,
            &progress,
        )
    }

    /// Returns `true` if any JSON output format was requested.
    pub fn is_json(&self) -> bool {
        self.json_format.is_some()
    }

    /// Build a child configuration for nested command execution.
    ///
    /// Nested commands must stay silent when the parent command owns the
    /// machine-readable output contract or has requested quiet mode.
    #[must_use]
    pub fn child_output_config(&self) -> Self {
        if self.is_json() || self.quiet {
            Self {
                json_format: None,
                quiet: true,
                progress: ProgressMode::None,
                progress_preference: ProgressPreference::None,
                ..self.clone()
            }
        } else {
            self.clone()
        }
    }

    /// Apply the resolved color choice to the `colored` crate's global override.
    ///
    /// Call this once, early in `parse_async()`, before any command runs.
    pub fn apply_color_override(&self) {
        match self.color {
            ColorChoice::Never => colored::control::set_override(false),
            ColorChoice::Always => {
                enable_windows_virtual_terminal_processing();
                colored::control::set_override(true);
            }
            ColorChoice::Auto => {
                enable_windows_virtual_terminal_processing();
                colored::control::unset_override();
            }
        }
    }
}

/// Best-effort enable ANSI virtual-terminal processing on Windows console
/// stdout and stderr. Redirected/non-console handles are left untouched.
/// No-op on non-Windows platforms.
pub fn enable_windows_virtual_terminal_processing() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{HANDLE, INVALID_HANDLE_VALUE},
            System::Console::{
                ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE,
                STD_OUTPUT_HANDLE, SetConsoleMode,
            },
        };

        for stream in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: `GetStdHandle` only returns a borrowed standard handle.
            let handle: HANDLE = unsafe { GetStdHandle(stream) };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                continue;
            }
            let mut mode = 0u32;
            // SAFETY: `handle` is a standard handle and `mode` is writable.
            // GetConsoleMode fails for pipes/files, leaving them untouched.
            if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
                continue;
            }
            if mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0 {
                continue;
            }
            // SAFETY: `handle` is a console handle and the requested mode only
            // adds the VT processing capability.
            let _ = unsafe { SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) };
        }
    }
}

// ---------------------------------------------------------------------------
// CommandOutput trait + emit helpers
// ---------------------------------------------------------------------------

/// Trait for command result types that support both human and JSON rendering.
///
/// Implementors must derive (or manually impl) `Serialize` for JSON mode and
/// provide a `render_human` method for the default text path.
pub trait CommandOutput: Serialize {
    /// Write a human-readable representation to `w`.
    fn render_human(&self, w: &mut dyn Write, config: &OutputConfig) -> io::Result<()>;
}

/// Emit a single value according to the active output mode.
///
/// - `Pretty` → pretty-printed JSON envelope `{"ok":true,"data":...}`
/// - `Compact` → single-line JSON envelope
/// - `Ndjson` → one JSON line (no envelope wrapper)
/// - `None` (human) → delegates to `CommandOutput::render_human`
pub fn emit<T: CommandOutput>(value: &T, config: &OutputConfig) -> CliResult<()> {
    let stdout = io::stdout();
    let mut w = stdout.lock();
    match config.json_format {
        Some(JsonFormat::Pretty) => {
            let data = serde_json::to_value(value)
                .map(normalize_json_value)
                .map_err(|e| stdout_json_error("serialize JSON output", e))?;
            let envelope = normalize_json_value(serde_json::json!({"ok": true, "data": data}));
            serde_json::to_writer_pretty(&mut w, &envelope)
                .map_err(|e| stdout_json_error("serialize JSON output", e))?;
            writeln!(w).map_err(|e| stdout_write_error("write JSON output", e))?;
        }
        Some(JsonFormat::Compact) => {
            let data = serde_json::to_value(value)
                .map(normalize_json_value)
                .map_err(|e| stdout_json_error("serialize JSON output", e))?;
            let envelope = normalize_json_value(serde_json::json!({"ok": true, "data": data}));
            serde_json::to_writer(&mut w, &envelope)
                .map_err(|e| stdout_json_error("serialize JSON output", e))?;
            writeln!(w).map_err(|e| stdout_write_error("write JSON output", e))?;
        }
        Some(JsonFormat::Ndjson) => {
            serde_json::to_writer(&mut w, value)
                .map_err(|e| stdout_json_error("serialize JSON output", e))?;
            writeln!(w).map_err(|e| stdout_write_error("write JSON output", e))?;
        }
        None => {
            value
                .render_human(&mut w, config)
                .map_err(|e| stdout_write_error("write output", e))?;
        }
    }
    Ok(())
}

/// Emit a JSON success envelope for commands that already have structured
/// machine-readable data but are not yet modeled as [`CommandOutput`].
pub fn emit_json_data<T: Serialize>(
    command: &str,
    data: &T,
    config: &OutputConfig,
) -> CliResult<()> {
    let bytes = json_command_envelope_bytes(command, data, config)?;
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writer
        .write_all(&bytes)
        .map_err(|e| stdout_write_error("write JSON output", e))
}

/// Render the JSON command envelope into memory, so `--output` can redirect it
/// without touching stdout.
pub fn json_command_envelope_bytes<T: Serialize>(
    command: &str,
    data: &T,
    config: &OutputConfig,
) -> CliResult<Vec<u8>> {
    let format = config.json_format.ok_or_else(|| {
        CliError::internal("emit_json_data called without an active JSON output mode")
    })?;
    let mut buffer = Vec::new();
    write_json_command_envelope(&mut buffer, command, data, format)
        .map_err(|e| stdout_write_error("write JSON output", e))?;
    Ok(buffer)
}

/// Emit each item in an iterator as a separate NDJSON line, or collect into a
/// JSON array envelope, or render human-readable text.
pub fn emit_list<T: CommandOutput>(items: &[T], config: &OutputConfig) -> CliResult<()> {
    let stdout = io::stdout();
    let mut w = stdout.lock();
    match config.json_format {
        Some(JsonFormat::Pretty) => {
            let data = serde_json::to_value(items)
                .map(normalize_json_value)
                .map_err(|e| stdout_json_error("serialize JSON output", e))?;
            let envelope = normalize_json_value(serde_json::json!({"ok": true, "data": data}));
            serde_json::to_writer_pretty(&mut w, &envelope)
                .map_err(|e| stdout_json_error("serialize JSON output", e))?;
            writeln!(w).map_err(|e| stdout_write_error("write JSON output", e))?;
        }
        Some(JsonFormat::Compact) => {
            let data = serde_json::to_value(items)
                .map(normalize_json_value)
                .map_err(|e| stdout_json_error("serialize JSON output", e))?;
            let envelope = normalize_json_value(serde_json::json!({"ok": true, "data": data}));
            serde_json::to_writer(&mut w, &envelope)
                .map_err(|e| stdout_json_error("serialize JSON output", e))?;
            writeln!(w).map_err(|e| stdout_write_error("write JSON output", e))?;
        }
        Some(JsonFormat::Ndjson) => {
            for item in items {
                serde_json::to_writer(&mut w, item)
                    .map_err(|e| stdout_json_error("serialize JSON output", e))?;
                writeln!(w).map_err(|e| stdout_write_error("write JSON output", e))?;
            }
        }
        None => {
            for item in items {
                item.render_human(&mut w, config)
                    .map_err(|e| stdout_write_error("write output", e))?;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// info_println! macro
// ---------------------------------------------------------------------------

/// Print to stdout only when quiet mode is **not** active.
///
/// Usage mirrors `println!` but takes an `&OutputConfig` as the first argument:
/// ```ignore
/// info_println!(output, "Switched to branch '{}'", branch_name);
/// ```
#[macro_export]
macro_rules! info_println {
    ($config:expr, $($arg:tt)*) => {
        if !$config.quiet {
            println!($($arg)*);
        }
    };
}

// ---------------------------------------------------------------------------
// Warning tracker (for --exit-code-on-warning)
// ---------------------------------------------------------------------------

static WARNING_EMITTED: AtomicBool = AtomicBool::new(false);

/// Record that a warning was emitted during command execution.
///
/// Called from `emit_legacy_stderr()` when it detects a `"warning: "` prefix,
/// and may be called explicitly by commands that issue warnings.
pub fn record_warning() {
    WARNING_EMITTED.store(true, Ordering::Relaxed);
}

/// Messages recorded by [`record_warning_message`], in emission order.
///
/// Warnings raised by repository-level preflight (before any command runs)
/// have no command-owned warning list to join, yet they DO trip the
/// `--exit-code-on-warning` tracker. Buffering them here lets a command's
/// structured envelope carry them, so `--json` never reports exit 9 with an
/// empty `warnings[]` — the "no stderr-only bypass" rule.
static PENDING_WARNINGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Record a warning AND retain its text for a structured envelope.
pub fn record_warning_message(message: String) {
    record_warning();
    PENDING_WARNINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(message);
}

/// Snapshot the buffered preflight warnings (leaves them in place: several
/// envelopes may render within one invocation).
pub fn pending_warning_messages() -> Vec<String> {
    PENDING_WARNINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Returns `true` if [`record_warning`] was called at least once.
pub fn warning_was_emitted() -> bool {
    WARNING_EMITTED.load(Ordering::Relaxed)
}

/// Whether the active invocation renders a structured (JSON) envelope.
///
/// Set once by the CLI after argument parsing. Warning emitters consult it so
/// a warning raised BEFORE any command runs is buffered into the envelope
/// instead of leaking onto stderr, which is what keeps the "JSON delivers
/// warnings only through `data.warnings[]`" contract exact.
static STRUCTURED_OUTPUT: AtomicBool = AtomicBool::new(false);

/// Whether `--color[=<when>]` or `--no-color` was explicitly passed on the CLI
/// for the current invocation.
static EXPLICIT_COLOR_FLAG: AtomicBool = AtomicBool::new(false);

/// Resolved progress mode for the current invocation, so deep helpers (such as
/// a promisor lazy fetch) can honour the global `--progress` setting without
/// threading an [`OutputConfig`] through every object read.
static GLOBAL_PROGRESS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Record the resolved progress mode for helpers that have no `OutputConfig`.
pub fn set_global_progress(mode: ProgressMode) {
    let encoded = match mode {
        ProgressMode::None => 0,
        ProgressMode::Text => 1,
        ProgressMode::Json => 2,
    };
    GLOBAL_PROGRESS.store(encoded, std::sync::atomic::Ordering::Relaxed);
}

/// The progress mode of the current invocation (`None` when unset).
pub fn global_progress() -> ProgressMode {
    match GLOBAL_PROGRESS.load(std::sync::atomic::Ordering::Relaxed) {
        1 => ProgressMode::Text,
        2 => ProgressMode::Json,
        _ => ProgressMode::None,
    }
}

/// Declare whether this invocation renders a structured envelope.
pub fn set_structured_output(active: bool) {
    STRUCTURED_OUTPUT.store(active, Ordering::Relaxed);
}

/// Whether this invocation renders a structured envelope.
pub fn structured_output_active() -> bool {
    STRUCTURED_OUTPUT.load(Ordering::Relaxed)
}

/// Record whether `--color[=<when>]` or `--no-color` was explicitly supplied
/// on the CLI for the current invocation.
pub fn set_explicit_color(explicit: bool) {
    EXPLICIT_COLOR_FLAG.store(explicit, Ordering::Relaxed);
}

/// Whether `--color[=<when>]` or `--no-color` was explicitly supplied on the
/// CLI for the current invocation.
pub fn explicit_color_active() -> bool {
    EXPLICIT_COLOR_FLAG.load(Ordering::Relaxed)
}

/// Reset the warning tracker before each top-level CLI invocation.
pub fn reset_warning_tracker() {
    WARNING_EMITTED.store(false, Ordering::Relaxed);
    STRUCTURED_OUTPUT.store(false, Ordering::Relaxed);
    EXPLICIT_COLOR_FLAG.store(false, Ordering::Relaxed);
    PENDING_WARNINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

// ---------------------------------------------------------------------------
// ProgressReporter
// ---------------------------------------------------------------------------

/// Unified progress reporter that adapts to the resolved [`ProgressMode`].
///
/// - `Text` → wraps an `indicatif::ProgressBar` on stderr.
/// - `Json` → emits NDJSON progress events to stderr.
/// - `None` → all calls are no-ops.
pub struct ProgressReporter {
    mode: ProgressMode,
    task: String,
    bar: Option<ProgressBar>,
    total: Option<u64>,
}

impl ProgressReporter {
    /// Create a new reporter for the given task name.
    ///
    /// `total` is `Some(n)` for determinate progress or `None` for a spinner.
    pub fn new(task: &str, total: Option<u64>, config: &OutputConfig) -> Self {
        let mode = config.progress;
        let bar = match mode {
            ProgressMode::Text => {
                let pb = if let Some(len) = total {
                    let pb = ProgressBar::new(len);
                    let style = match ProgressStyle::default_bar().template(
                        "{spinner:.magenta} [{elapsed_precise}] [{bar:40.green/white}] {bytes}/{total_bytes} ({eta}) {bytes_per_sec}",
                    ) {
                        Ok(style) => style.progress_chars("=> "),
                        Err(err) => {
                            tracing::warn!("failed to build progress bar template: {err}");
                            ProgressStyle::default_bar()
                        }
                    };
                    pb.set_style(style);
                    pb
                } else {
                    ProgressBar::new_spinner()
                };
                Some(pb)
            }
            _ => None,
        };

        Self {
            mode,
            task: task.to_string(),
            bar,
            total,
        }
    }

    /// Update progress to `current` (out of the total set at construction).
    pub fn tick(&self, current: u64) {
        match self.mode {
            ProgressMode::Text => {
                if let Some(bar) = &self.bar {
                    bar.set_position(current);
                }
            }
            ProgressMode::Json => {
                let event = serde_json::json!({
                    "event": "progress",
                    "task": self.task,
                    "current": current,
                    "total": self.total,
                });
                // Progress goes to stderr to keep stdout clean for data.
                let _ = writeln!(io::stderr(), "{}", event);
            }
            ProgressMode::None => {}
        }
    }

    /// Mark the task as finished.
    pub fn finish(&self) {
        match self.mode {
            ProgressMode::Text => {
                if let Some(bar) = &self.bar {
                    bar.finish_and_clear();
                }
            }
            ProgressMode::Json => {
                let event = serde_json::json!({
                    "event": "progress_done",
                    "task": self.task,
                });
                let _ = writeln!(io::stderr(), "{}", event);
            }
            ProgressMode::None => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use colored::Colorize;
    use serial_test::serial;

    use super::*;

    struct ColorOverrideReset;

    impl Drop for ColorOverrideReset {
        fn drop(&mut self) {
            colored::control::unset_override();
        }
    }

    #[test]
    fn default_is_human_mode() {
        let config = OutputConfig::default();
        assert!(config.json_format.is_none());
        assert_eq!(config.color, ColorChoice::Auto);
        assert!(config.pager);
        assert!(!config.quiet);
        assert!(!config.exit_code_on_warning);
        assert_eq!(config.progress_preference, ProgressPreference::Auto);
    }

    #[test]
    fn resolve_machine_mode() {
        let config = OutputConfig::resolve(
            None,  // json
            true,  // machine
            false, // no_pager
            "auto", false, // quiet
            false, // exit_code_on_warning
            "auto",
        );
        assert_eq!(config.json_format, Some(JsonFormat::Ndjson));
        assert_eq!(config.color, ColorChoice::Never);
        assert!(!config.pager);
        assert!(config.quiet);
        assert_eq!(config.progress, ProgressMode::None);
        assert_eq!(config.progress_preference, ProgressPreference::Auto);
    }

    #[test]
    fn resolve_json_without_value() {
        let config =
            OutputConfig::resolve(Some("pretty"), false, false, "auto", false, false, "auto");
        assert_eq!(config.json_format, Some(JsonFormat::Pretty));
        // JSON mode disables pager
        assert!(!config.pager);
    }

    #[test]
    fn resolve_json_compact() {
        let config =
            OutputConfig::resolve(Some("compact"), false, false, "auto", false, false, "auto");
        assert_eq!(config.json_format, Some(JsonFormat::Compact));
    }

    #[test]
    fn resolve_json_ndjson() {
        let config =
            OutputConfig::resolve(Some("ndjson"), false, false, "auto", false, false, "auto");
        assert_eq!(config.json_format, Some(JsonFormat::Ndjson));
    }

    #[test]
    fn resolve_color_never() {
        let config = OutputConfig::resolve(None, false, false, "never", false, false, "auto");
        assert_eq!(config.color, ColorChoice::Never);
    }

    #[test]
    fn resolve_color_always() {
        let config = OutputConfig::resolve(None, false, false, "always", false, false, "auto");
        assert_eq!(config.color, ColorChoice::Always);
    }

    #[test]
    #[serial(env)]
    fn resolve_term_dumb_disables_auto_color() {
        let _term = crate::utils::test::ScopedEnvVar::set("TERM", "dumb");

        let config = OutputConfig::resolve(None, false, false, "auto", false, false, "auto");
        assert_eq!(config.color, ColorChoice::Never);

        let explicit = OutputConfig::resolve(None, false, false, "always", false, false, "auto");
        assert_eq!(explicit.color, ColorChoice::Always);
    }

    #[test]
    fn resolve_no_pager() {
        let config = OutputConfig::resolve(None, false, true, "auto", false, false, "auto");
        assert!(!config.pager);
    }

    #[test]
    fn resolve_quiet_suppresses_progress() {
        let config = OutputConfig::resolve(None, false, false, "auto", true, false, "auto");
        assert!(config.quiet);
        assert_eq!(config.progress, ProgressMode::None);
    }

    #[test]
    fn resolve_explicit_progress_json() {
        let config = OutputConfig::resolve(None, false, false, "auto", false, false, "json");
        assert_eq!(config.progress, ProgressMode::Json);
        assert_eq!(config.progress_preference, ProgressPreference::Json);
    }

    #[test]
    fn resolve_explicit_progress_none() {
        let config = OutputConfig::resolve(None, false, false, "auto", false, false, "none");
        assert_eq!(config.progress, ProgressMode::None);
        assert_eq!(config.progress_preference, ProgressPreference::None);
    }

    #[test]
    fn resolve_exit_code_on_warning() {
        let config = OutputConfig::resolve(None, false, false, "auto", false, true, "auto");
        assert!(config.exit_code_on_warning);
    }

    #[test]
    #[serial(warning_tracker)]
    fn warning_tracker() {
        reset_warning_tracker();
        assert!(!warning_was_emitted());
        record_warning();
        assert!(warning_was_emitted());
        reset_warning_tracker();
        assert!(!warning_was_emitted());
    }

    #[test]
    fn resolve_from_argv_machine_overrides_json_pretty() {
        let argv: Vec<std::ffi::OsString> = ["libra", "--machine", "--json", "status"]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect();

        let config = OutputConfig::resolve_from_argv(&argv);

        assert_eq!(config.json_format, Some(JsonFormat::Ndjson));
        assert!(config.quiet);
    }

    #[test]
    fn resolve_from_argv_supports_clustered_short_flags() {
        let argv: Vec<std::ffi::OsString> = ["libra", "-qJ", "status"]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect();

        let config = OutputConfig::resolve_from_argv(&argv);

        assert_eq!(config.json_format, Some(JsonFormat::Pretty));
        assert!(config.quiet);
    }

    #[test]
    fn resolve_from_argv_no_color_sets_never() {
        let argv: Vec<std::ffi::OsString> = ["libra", "--color=always", "--no-color", "status"]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect();

        let config = OutputConfig::resolve_from_argv(&argv);

        assert_eq!(config.color, ColorChoice::Never);
    }

    #[test]
    fn resolve_from_argv_respects_root_c_operand_and_local_c_boundaries() {
        let sep_machine: Vec<std::ffi::OsString> = ["libra", "-c", "--machine", "status"]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect();
        assert!(!OutputConfig::resolve_from_argv(&sep_machine).is_json());

        let sep_json: Vec<std::ffi::OsString> = ["libra", "-c", "--json", "status"]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect();
        assert!(!OutputConfig::resolve_from_argv(&sep_json).is_json());

        let joined_machine: Vec<std::ffi::OsString> = ["libra", "-c--machine", "status"]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect();
        assert!(!OutputConfig::resolve_from_argv(&joined_machine).is_json());

        let external_json: Vec<std::ffi::OsString> =
            ["libra", "-c", "--machine", "--json", "status"]
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect();
        assert_eq!(
            OutputConfig::resolve_from_argv(&external_json).json_format,
            Some(JsonFormat::Pretty)
        );

        let local_c: Vec<std::ffi::OsString> = ["libra", "grep", "-c", "--machine", "needle"]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect();
        assert_eq!(
            OutputConfig::resolve_from_argv(&local_c).json_format,
            Some(JsonFormat::Ndjson)
        );

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let non_utf8_sep = vec![
                std::ffi::OsString::from("libra"),
                std::ffi::OsString::from("-c"),
                std::ffi::OsString::from_vec(b"core.k=\xff".to_vec()),
                std::ffi::OsString::from("--machine"),
                std::ffi::OsString::from("status"),
            ];
            assert_eq!(
                OutputConfig::resolve_from_argv(&non_utf8_sep).json_format,
                Some(JsonFormat::Ndjson)
            );
            let non_utf8_joined = vec![
                std::ffi::OsString::from("libra"),
                std::ffi::OsString::from_vec(b"-ccore.k=\xff".to_vec()),
                std::ffi::OsString::from("--machine"),
                std::ffi::OsString::from("status"),
            ];
            assert_eq!(
                OutputConfig::resolve_from_argv(&non_utf8_joined).json_format,
                Some(JsonFormat::Ndjson)
            );
        }
    }

    #[test]
    #[serial(cwd, env)]
    fn apply_color_override_auto_clears_previous_override() {
        let _guard = ColorOverrideReset;

        // Force colors on, verify the override takes effect.
        colored::control::set_override(true);
        assert!(
            "x".red().to_string().contains("\u{1b}["),
            "forced override should enable ANSI colors"
        );

        // Switch to "never" and verify colors are disabled.
        OutputConfig::resolve(None, false, false, "never", false, false, "auto")
            .apply_color_override();
        assert!(
            !"x".red().to_string().contains("\u{1b}["),
            "never mode should disable ANSI colors"
        );

        // Switch to "auto" — the override should be cleared, so the
        // library falls back to terminal detection.  We only assert that
        // the transition did not panic; the actual coloring depends on
        // whether stdout is a TTY.
        OutputConfig::default().apply_color_override();
    }

    #[test]
    fn rs07_argv_scan_stops_at_end_of_options() {
        let argv: Vec<String> = ["libra", "reset", "--end-of-options", "--json"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let config = OutputConfig::resolve_from_argv(&argv);
        assert!(
            !config.is_json(),
            "flags after --end-of-options must not enable JSON mode"
        );
    }

    #[test]
    fn rs07_argv_scan_honors_flags_before_end_of_options() {
        let argv: Vec<String> = ["libra", "--json", "reset", "--end-of-options", "x"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let config = OutputConfig::resolve_from_argv(&argv);
        assert!(
            config.is_json(),
            "flags before --end-of-options must still enable JSON mode"
        );
    }
}

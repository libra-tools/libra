//! Cross-platform shell command construction for user-configured editors,
//! filters, textconv helpers, and other external tools.
//!
//! On Unix the configured command is evaluated by `/bin/sh -c` and appended
//! arguments are passed positionally through `"$@"`, so file names never need
//! to be interpolated into shell source. On Windows the command runs through
//! `cmd.exe /V:OFF /S /C` with a single raw command line whose arguments are
//! escaped for both `cmd.exe` and the MSVCRT argv parser.

use std::{
    ffi::{OsStr, OsString},
    io,
    process::Command,
};

use anyhow::{Result, anyhow};

/// The null device name expected by external tools on this platform.
pub fn null_device_path() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

fn needs_windows_cmd_escaping(arg: &str) -> bool {
    arg.is_empty()
        || arg.chars().any(|ch| {
            matches!(
                ch,
                ' ' | '\t'
                    | '^'
                    | '&'
                    | '|'
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '"'
                    | '%'
                    | '!'
                    | ';'
                    | ','
                    | '='
            )
        })
}

/// Escape a single forwarded argument for safe appending to a Windows
/// `cmd.exe /C` command line.
///
/// Compiled unconditionally on all platforms so Windows command-injection
/// defenses are continuously unit-tested on Linux/macOS CI as well as Windows.
///
/// Rules:
/// 1. Rejects `\0`, `\r`, and `\n` with `Err` because `cmd.exe` cannot safely
///    quote NUL bytes or command-terminating line breaks.
/// 2. Empty arguments become `""`.
/// 3. Non-empty arguments containing no `cmd.exe` metacharacters or whitespace
///    pass through unchanged.
/// 4. All other arguments are encoded as double-quoted chunks (`"..."`) so
///    `cmd.exe` treats `& | < > ( ) ^ ; , =`, spaces, and tabs as literal text
///    while MSVCRT `CommandLineToArgvW` preserves single-argument boundaries,
///    breaking outside double quotes around characters that remain active
///    inside `cmd.exe` quotes:
///    - `"` -> `\^"` (escaped for both `cmd.exe` and MSVCRT without toggling
///      `cmd.exe` quote state),
///    - `%` -> `^%` (prevents `%VAR%` environment expansion, which `cmd.exe`
///      still evaluates inside double quotes), and
///    - `!` -> `^!` (prevents `!VAR!` delayed expansion).
/// 5. Trailing backslashes immediately preceding any closing `"` are doubled
///    per MSVCRT `CommandLineToArgvW` quoting rules.
pub fn escape_windows_cmd_arg(arg: &str) -> Result<String> {
    if arg.contains(['\0', '\r', '\n']) {
        return Err(anyhow!(
            "shell command argument contains unsupported control character (NUL, CR, or LF)"
        ));
    }
    if arg.is_empty() {
        return Ok("\"\"".to_string());
    }
    if !needs_windows_cmd_escaping(arg) {
        return Ok(arg.to_string());
    }

    let mut out = String::with_capacity(arg.len() + 4);
    let mut chunk = String::new();

    let flush_chunk = |out: &mut String, chunk: &mut String| {
        if chunk.is_empty() {
            return;
        }
        out.push('"');
        out.push_str(chunk);
        let trailing_bs = chunk.chars().rev().take_while(|&c| c == '\\').count();
        for _ in 0..trailing_bs {
            out.push('\\');
        }
        out.push('"');
        chunk.clear();
    };

    for ch in arg.chars() {
        match ch {
            '"' => {
                flush_chunk(&mut out, &mut chunk);
                out.push_str("\\^\"");
            }
            '%' => {
                flush_chunk(&mut out, &mut chunk);
                out.push_str("^%");
            }
            '!' => {
                flush_chunk(&mut out, &mut chunk);
                out.push_str("^!");
            }
            other => chunk.push(other),
        }
    }
    flush_chunk(&mut out, &mut chunk);

    Ok(out)
}

/// Strip a Win32 verbatim path prefix (`\\?\`) before passing a path to an
/// external program. `\\?\UNC\server\share` becomes `\\server\share`.
pub fn strip_windows_verbatim_prefix(value: &str) -> String {
    let Some(rest) = value.strip_prefix(r"\\?\") else {
        return value.to_string();
    };
    if rest
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UNC\\"))
    {
        format!(r"\\{}", &rest[4..])
    } else {
        rest.to_string()
    }
}

#[cfg(windows)]
fn normalize_windows_command_text(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut rest = command;
    while let Some(index) = rest.find(r"\\?\") {
        out.push_str(&rest[..index]);
        let after = &rest[index + 4..];
        if after
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UNC\\"))
        {
            out.push_str(r"\\");
            rest = &after[4..];
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn normalize_windows_argument(arg: &OsStr) -> Result<String> {
    let Some(text) = arg.to_str() else {
        return Err(anyhow!(
            "shell command argument contains invalid UTF-8 and cannot be safely quoted for cmd.exe"
        ));
    };
    Ok(strip_windows_verbatim_prefix(text))
}

/// Build the Windows `cmd.exe /C` command body for a configured command and
/// its forwarded arguments. Compiled unconditionally so escaping behavior is
/// covered by unit tests on every platform.
pub fn format_windows_shell_command(command: &str, args: &[OsString]) -> Result<String> {
    if command.contains('\0') {
        return Err(anyhow!("shell command contains NUL byte"));
    }
    let mut full = command.to_string();
    for raw in args {
        let normalized = normalize_windows_argument(raw)?;
        let escaped = escape_windows_cmd_arg(&normalized)?;
        full.push(' ');
        full.push_str(&escaped);
    }
    Ok(full)
}

#[cfg(windows)]
fn windows_cmd_for_full_line(full: &str) -> Command {
    use std::os::windows::process::CommandExt as _;

    let mut command = Command::new("cmd.exe");
    // `/V:OFF` disables delayed `!VAR!` expansion; `/S` deterministically
    // strips only the single outer quote pair around `full` so `cmd.exe`
    // parses `full` without MSVCRT `\"` mangling.
    command
        .arg("/V:OFF")
        .arg("/S")
        .arg("/C")
        .raw_arg(format!("\"{full}\""));
    command
}

#[cfg(windows)]
fn windows_noop_command(command: &str) -> Option<Command> {
    let code = match command.trim() {
        ":" | "true" | "true.exe" => 0,
        "false" | "false.exe" => 1,
        _ => return None,
    };
    Some(windows_cmd_for_full_line(&format!("exit /B {code}")))
}

#[cfg(windows)]
fn split_direct_windows_command(command: &str) -> Option<(&str, &str)> {
    let lower = command.to_ascii_lowercase();
    for extension in [".exe", ".cmd", ".bat", ".com"] {
        let mut search_from = 0usize;
        while let Some(relative) = lower[search_from..].find(extension) {
            let end = search_from + relative + extension.len();
            if end < command.len() && command.as_bytes()[end].is_ascii_whitespace() {
                let candidate = &command[..end];
                if std::path::Path::new(candidate).is_file() {
                    return Some((candidate, &command[end..]));
                }
            }
            search_from = end;
            if search_from >= lower.len() {
                break;
            }
        }
    }
    None
}

#[cfg(windows)]
fn prepare_windows_command_body(command: &str) -> Result<String> {
    if command.contains('\0') {
        return Err(anyhow!("shell command contains NUL byte"));
    }
    let normalized = normalize_windows_command_text(command);
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("shell command is empty"));
    }
    if !trimmed.starts_with('"') {
        if std::path::Path::new(trimmed).is_file() {
            return escape_windows_cmd_arg(trimmed);
        }
        if let Some((executable, rest)) = split_direct_windows_command(trimmed) {
            return Ok(format!("{}{rest}", escape_windows_cmd_arg(executable)?));
        }
    }
    Ok(normalized)
}

#[cfg(windows)]
fn windows_shebang_command(command: &str, args: &[OsString]) -> Result<Option<Command>> {
    use std::io::Read as _;

    let normalized = normalize_windows_command_text(command);
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let (exe, rest) = if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        let quote = if trimmed.starts_with('"') { '"' } else { '\'' };
        let Some(relative_end) = trimmed[1..].find(quote) else {
            return Ok(None);
        };
        let end = 1 + relative_end;
        let rest = &trimmed[end + 1..];
        if rest
            .chars()
            .next()
            .is_some_and(|ch| !ch.is_ascii_whitespace())
        {
            return Ok(None);
        }
        (&trimmed[1..end], rest)
    } else if std::path::Path::new(trimmed).is_file() {
        (trimmed, "")
    } else if let Some(ws) = trimmed.find(|ch: char| ch.is_ascii_whitespace()) {
        (&trimmed[..ws], &trimmed[ws..])
    } else {
        (trimmed, "")
    };

    if exe.is_empty() {
        return Ok(None);
    }
    let exe_path = std::path::Path::new(exe);
    if !exe_path.is_file() {
        return Ok(None);
    }
    let is_native_command = exe_path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "exe" | "cmd" | "bat" | "com"
            )
        });
    if is_native_command {
        return Ok(None);
    }
    if rest.chars().any(|ch| {
        matches!(
            ch,
            '&' | '|' | '<' | '>' | '^' | ';' | '%' | '(' | ')' | '`' | '$' | '\r' | '\n'
        )
    }) {
        return Ok(None);
    }

    let Ok(file) = std::fs::File::open(exe_path) else {
        return Ok(None);
    };
    let mut header = Vec::with_capacity(512);
    if file.take(512).read_to_end(&mut header).is_err() {
        return Ok(None);
    }
    if crate::utils::windows_hooks::parse_windows_shebang(&header).is_none() {
        return Ok(None);
    }

    let inline = rest.trim();
    let mut all_args = if inline.is_empty() {
        Vec::new()
    } else {
        match crate::utils::command_line::split_windows_command_line(inline) {
            Ok(args) => args,
            Err(_) => return Ok(None),
        }
    };
    for arg in args {
        let Ok(normalized) = normalize_windows_argument(arg) else {
            return Ok(None);
        };
        all_args.push(normalized);
    }

    match crate::utils::windows_hooks::windows_hook_command(exe_path, &all_args) {
        Ok(plan) => {
            let mut cmd = Command::new(&plan.program);
            plan.configure_std_command(&mut cmd);
            Ok(Some(cmd))
        }
        Err(message) => Err(anyhow!(message)),
    }
}

/// Build a `Command` that runs `command` through the platform shell and
/// appends `args` without interpolating them into shell source.
pub fn build_shell_command(command: &str, args: &[OsString]) -> Result<Command> {
    if command.contains('\0') {
        return Err(anyhow!("shell command contains NUL byte"));
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;

        for arg in args {
            if arg.as_bytes().contains(&0) {
                return Err(anyhow!(
                    "shell command argument contains unsupported NUL control character"
                ));
            }
        }
        let mut process = Command::new("sh");
        if args.is_empty() {
            process.arg("-c").arg(command);
        } else {
            process
                .arg("-c")
                .arg(format!("{command} \"$@\""))
                .arg("sh")
                .args(args);
        }
        Ok(process)
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;

        for arg in args {
            if arg.encode_wide().any(|unit| unit == 0) {
                return Err(anyhow!(
                    "shell command argument contains unsupported NUL control character"
                ));
            }
        }
        if let Some(noop) = windows_noop_command(command) {
            return Ok(noop);
        }
        if let Some(shebang_cmd) = windows_shebang_command(command, args)? {
            return Ok(shebang_cmd);
        }
        let body = prepare_windows_command_body(command)?;
        let full = format_windows_shell_command(&body, args)?;
        Ok(windows_cmd_for_full_line(&full))
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = args;
        Err(anyhow!(
            "shell command execution is unsupported on this platform"
        ))
    }
}

/// Build a `Command` that executes an already-formatted shell script with no
/// additional positional arguments.
pub fn build_shell_script(script: &OsStr) -> io::Result<Command> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;

        if script.as_bytes().contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shell script contains an interior NUL byte",
            ));
        }
        let mut process = Command::new("sh");
        process.arg("-c").arg(script);
        Ok(process)
    }

    #[cfg(windows)]
    {
        let Some(text) = script.to_str() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows shell script is not valid UTF-8",
            ));
        };
        if text.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shell script contains an interior NUL byte",
            ));
        }
        let normalized = normalize_windows_command_text(text);
        Ok(windows_cmd_for_full_line(&normalized))
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = script;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "shell command execution is unsupported on this platform",
        ))
    }
}

/// Build a shell command for Git-compatible foreign commands such as
/// `mergetool.<tool>.cmd`, `submodule foreach`, and `rebase --exec`.
///
/// These commands are POSIX shell snippets by Git contract. On Windows this
/// prefers Git for Windows' `sh.exe` so `$VAR` expansion and POSIX utilities
/// work; only when no `sh.exe` can be found does it fall back to cmd.exe.
pub fn build_git_posix_shell_script(script: &OsStr) -> io::Result<Command> {
    #[cfg(unix)]
    {
        build_shell_script(script)
    }

    #[cfg(windows)]
    {
        let Some(text) = script.to_str() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows shell script is not valid UTF-8",
            ));
        };
        let normalized = normalize_git_posix_shell_script(text)?;
        if let Some(shell) = find_windows_git_posix_shell() {
            let mut process = Command::new(shell);
            process.arg("-c").arg(&normalized);
            Ok(process)
        } else {
            Ok(windows_cmd_for_full_line(&windows_git_posix_cmd_payload(
                &normalized,
            )))
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = script;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "shell command execution is unsupported on this platform",
        ))
    }
}

/// Build a `Command` for a Git-compatible POSIX shell command plus forwarded
/// positional arguments. On Windows this prefers Git for Windows' `sh.exe` so
/// assignments and POSIX syntax work; only when no `sh.exe` can be found does it
/// fall back to cmd.exe.
pub fn build_git_posix_shell_command(command: &str, args: &[OsString]) -> Result<Command> {
    if command.contains('\0') {
        return Err(anyhow!("shell command contains NUL byte"));
    }

    #[cfg(unix)]
    {
        build_shell_command(command, args)
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;

        for arg in args {
            if arg.encode_wide().any(|unit| unit == 0) {
                return Err(anyhow!(
                    "shell command argument contains unsupported NUL control character"
                ));
            }
        }
        if args.is_empty() {
            return Ok(build_git_posix_shell_script(OsStr::new(command))?);
        }
        if let Some(shell) = find_windows_git_posix_shell() {
            let normalized = normalize_windows_command_text(command);
            if normalized.trim().is_empty() {
                return Err(anyhow!("shell command is empty"));
            }
            let mut process = Command::new(shell);
            process
                .arg("-c")
                .arg(format!("{normalized} \"$@\""))
                .arg("sh")
                .args(args);
            return Ok(process);
        }
        let body = prepare_windows_command_body(command)?;
        let full = format_windows_shell_command(&body, args)?;
        Ok(windows_cmd_for_full_line(&windows_git_posix_cmd_payload(
            &full,
        )))
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = args;
        Err(anyhow!(
            "Git-compatible POSIX shell execution is unsupported on this platform"
        ))
    }
}

/// Return `(program, args)` for executing a Git-compatible POSIX shell snippet.
///
/// `libra-ai::sandbox::CommandSpec` requires owned strings, so `rebase --exec`
/// uses this pair to replace the default cmd.exe shell command while retaining
/// the sandbox's environment and timeout construction.
pub fn git_posix_shell_invocation(script: &str) -> io::Result<(String, Vec<String>)> {
    if script.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "shell script contains an interior NUL byte",
        ));
    }

    #[cfg(unix)]
    {
        Ok(("sh".to_string(), vec!["-c".to_string(), script.to_string()]))
    }

    #[cfg(windows)]
    {
        let normalized = normalize_windows_command_text(script);
        Ok(windows_git_posix_invocation(&normalized))
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = script;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "shell command execution is unsupported on this platform",
        ))
    }
}

#[cfg(windows)]
fn normalize_git_posix_shell_script(script: &str) -> io::Result<String> {
    if script.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "shell script contains an interior NUL byte",
        ));
    }
    Ok(normalize_windows_command_text(script))
}

#[cfg(windows)]
fn find_windows_git_posix_shell() -> Option<std::path::PathBuf> {
    crate::utils::windows_hooks::find_git_for_windows_script_host("sh.exe")
        .or_else(|| crate::utils::windows_hooks::find_windows_program_on_path("sh.exe"))
}

#[cfg(windows)]
fn windows_git_posix_cmd_payload(script: &str) -> String {
    let script = match script.trim() {
        ":" | "true" | "true.exe" => "exit /B 0",
        "false" | "false.exe" => "exit /B 1",
        _ => script,
    };
    // A redirected cmd.exe would otherwise write legacy OEM/ACP bytes. Switch
    // its output code page so callers decoding captured output as UTF-8 do not
    // turn localized diagnostics into replacement-character mojibake.
    format!("chcp 65001>NUL & {script}")
}

#[cfg(windows)]
fn windows_git_posix_invocation(script: &str) -> (String, Vec<String>) {
    if let Some(shell) = find_windows_git_posix_shell() {
        return (
            shell.to_string_lossy().into_owned(),
            vec!["-c".to_string(), script.to_string()],
        );
    }
    (
        "cmd.exe".to_string(),
        vec![
            "/V:OFF".to_string(),
            "/S".to_string(),
            "/C".to_string(),
            windows_git_posix_cmd_payload(script),
        ],
    )
}

/// Decode captured Windows shell output as UTF-8 first, then by the active
/// console/OEM/ACP code page. This prevents localized cmd.exe diagnostics from
/// becoming U+FFFD replacement characters when `from_utf8` fails.
pub fn decode_windows_command_output(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Globalization::{CP_UTF8, GetACP, GetOEMCP},
            System::Console::GetConsoleOutputCP,
        };

        // SAFETY: all three functions take no pointers and return the active
        // code-page identifiers.
        let candidates = unsafe { [GetConsoleOutputCP(), GetOEMCP(), GetACP()] };
        for code_page in candidates {
            if code_page != 0
                && code_page != CP_UTF8
                && let Some(text) = decode_windows_code_page(bytes, code_page)
            {
                return text;
            }
        }
        let (text, _, _) = encoding_rs::WINDOWS_1252.decode(bytes);
        text.into_owned()
    }

    #[cfg(not(windows))]
    {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

#[cfg(windows)]
fn decode_windows_code_page(bytes: &[u8], code_page: u32) -> Option<String> {
    use std::ptr::null_mut;

    use windows_sys::Win32::Globalization::MultiByteToWideChar;

    if bytes.is_empty() {
        return Some(String::new());
    }
    let length = i32::try_from(bytes.len()).ok()?;
    // SAFETY: `bytes` is live for both calls; the first call only measures the
    // required UTF-16 count for the requested code page.
    let required =
        unsafe { MultiByteToWideChar(code_page, 0, bytes.as_ptr(), length, null_mut(), 0) };
    if required <= 0 {
        return None;
    }
    let mut wide = vec![0u16; required as usize];
    // SAFETY: `wide` has capacity `required` and `bytes` remains live.
    let written = unsafe {
        MultiByteToWideChar(
            code_page,
            0,
            bytes.as_ptr(),
            length,
            wide.as_mut_ptr(),
            required,
        )
    };
    if written != required {
        return None;
    }
    Some(String::from_utf16_lossy(&wide))
}

/// Quote one argument for interpolation into a platform shell script. Unix
/// preserves arbitrary non-UTF-8 path bytes inside single quotes; Windows uses
/// `cmd.exe` double-quote escaping and removes any `\\?\` prefix first.
pub fn quote_shell_argument(value: &OsStr) -> Result<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

        let bytes = value.as_bytes();
        if bytes.contains(&0) {
            return Err(anyhow!("shell argument contains an interior NUL byte"));
        }
        let mut quoted = Vec::with_capacity(bytes.len() + 2);
        quoted.push(b'\'');
        for byte in bytes {
            if *byte == b'\'' {
                quoted.extend_from_slice(b"'\\''");
            } else {
                quoted.push(*byte);
            }
        }
        quoted.push(b'\'');
        Ok(OsString::from_vec(quoted))
    }

    #[cfg(windows)]
    {
        let normalized = normalize_windows_argument(value)?;
        Ok(OsString::from(escape_windows_cmd_arg(&normalized)?))
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = value;
        Err(anyhow!(
            "shell argument quoting is unsupported on this platform"
        ))
    }
}

/// Quote one argument for interpolation into a Git-contract POSIX shell
/// snippet. On Windows this strips `\\?\` prefixes and uses POSIX
/// single-quote escaping (with `/` separators) when Git's `sh.exe` is
/// available; when only the `cmd.exe` fallback exists it uses cmd quoting.
pub fn quote_git_posix_shell_argument(value: &OsStr) -> Result<OsString> {
    #[cfg(unix)]
    {
        quote_shell_argument(value)
    }

    #[cfg(windows)]
    {
        let normalized = normalize_windows_argument(value)?;
        if find_windows_git_posix_shell().is_none() {
            return Ok(OsString::from(escape_windows_cmd_arg(&normalized)?));
        }
        let normalized = normalized.replace('\\', "/");
        let mut quoted = String::with_capacity(normalized.len() + 2);
        quoted.push('\'');
        for ch in normalized.chars() {
            if ch == '\'' {
                quoted.push_str("'\\''");
            } else {
                quoted.push(ch);
            }
        }
        quoted.push('\'');
        Ok(OsString::from(quoted))
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = value;
        Err(anyhow!(
            "Git POSIX shell argument quoting is unsupported on this platform"
        ))
    }
}

/// Replace every occurrence of `placeholder` in a Git-contract POSIX shell
/// snippet with a safely quoted representation of `value`.
pub fn expand_git_posix_shell_placeholder(
    command: &str,
    placeholder: &str,
    value: &OsStr,
) -> Result<OsString> {
    expand_shell_placeholder_with(command, placeholder, value, quote_git_posix_shell_argument)
}

/// Replace every occurrence of `placeholder` in `command` with a
/// platform-quoted representation of `value`.
pub fn expand_shell_placeholder(
    command: &str,
    placeholder: &str,
    value: &OsStr,
) -> Result<OsString> {
    expand_shell_placeholder_with(command, placeholder, value, quote_shell_argument)
}

fn expand_shell_placeholder_with(
    command: &str,
    placeholder: &str,
    value: &OsStr,
    quote: fn(&OsStr) -> Result<OsString>,
) -> Result<OsString> {
    if placeholder.is_empty() {
        return Err(anyhow!("shell placeholder must not be empty"));
    }
    let quoted = quote(value)?;
    let mut out = OsString::new();
    let mut rest = command;
    while let Some(index) = rest.find(placeholder) {
        out.push(&rest[..index]);
        out.push(&quoted);
        rest = &rest[index + placeholder.len()..];
    }
    out.push(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_posix_shell_command_forwards_arguments_positionally() {
        let output = build_git_posix_shell_command("echo", &[OsString::from("hello world")])
            .expect("build Git POSIX shell command")
            .output()
            .expect("run Git POSIX shell command");
        assert!(
            output.status.success(),
            "command failed: {}",
            decode_windows_command_output(&output.stderr)
        );
        assert_eq!(
            decode_windows_command_output(&output.stdout).trim_end_matches(['\r', '\n']),
            "hello world"
        );
    }

    #[test]
    fn windows_command_builder_uses_double_quotes_without_posix_single_quotes() {
        let formatted = format_windows_shell_command(
            "notepad.exe",
            &[OsString::from(r"\\?\C:\Users\Test User\COMMIT EDITMSG")],
        )
        .expect("format windows command");
        assert_eq!(
            formatted,
            r#"notepad.exe "C:\Users\Test User\COMMIT EDITMSG""#
        );
        assert!(
            !formatted.contains('\''),
            "POSIX single quotes leak into cmd: {formatted}"
        );
    }

    #[test]
    fn windows_command_builder_escapes_metacharacters_and_preserves_apostrophes() {
        let formatted = format_windows_shell_command(
            "tool.cmd",
            &[OsString::from(r"C:\tmp\it's & %TEMP%!.txt")],
        )
        .expect("format windows command");
        assert!(formatted.contains("it's"), "{formatted}");
        assert!(formatted.contains("^%"), "{formatted}");
        assert!(formatted.contains("^!"), "{formatted}");
        assert!(formatted.contains('"'), "{formatted}");
        assert!(!formatted.contains("'C:"), "{formatted}");
    }

    #[test]
    fn windows_verbatim_prefixes_are_stripped_before_execution() {
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\temp with spaces\message.txt"),
            r"C:\temp with spaces\message.txt"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\server\share\dir\message.txt"),
            r"\\server\share\dir\message.txt"
        );
        assert_eq!(
            format_windows_shell_command(
                "editor.exe",
                &[OsString::from(r"\\?\C:\a b\message.txt")]
            )
            .expect("format path"),
            r#"editor.exe "C:\a b\message.txt""#
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_shebang_command_detects_scripts_and_defers_shell_syntax() {
        let directory = tempfile::tempdir().expect("create tempdir");
        let script = directory.path().join("editor.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 7\n").expect("write shebang script");
        let script_text = script.to_string_lossy().into_owned();

        match windows_shebang_command(&script_text, &[OsString::from("file.txt")]) {
            Ok(Some(_)) => {}
            Ok(None) => panic!("shebang script should be detected"),
            Err(error) => assert!(
                error
                    .to_string()
                    .contains("requires shebang interpreter 'sh'"),
                "unexpected shebang error: {error}"
            ),
        }

        assert!(matches!(
            windows_shebang_command(&format!("{script_text} & echo hi"), &[]),
            Ok(None)
        ));

        let batch = directory.path().join("editor.cmd");
        std::fs::write(&batch, "#!/bin/sh\n").expect("write batch script");
        let batch_text = batch.to_string_lossy().into_owned();
        assert!(matches!(
            windows_shebang_command(&batch_text, &[]),
            Ok(None)
        ));
    }

    #[test]
    fn null_device_matches_platform() {
        assert_eq!(
            null_device_path(),
            if cfg!(windows) { "NUL" } else { "/dev/null" }
        );
    }

    #[test]
    fn shell_command_arguments_round_trip_spaces_and_quotes() {
        let mut command = build_shell_command("echo", &[OsString::from("a path with spaces")])
            .expect("build shell command");
        let output = command.output().expect("execute shell command");
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            stdout.trim_end_matches(['\r', '\n']).trim_matches('"'),
            "a path with spaces"
        );
    }

    #[test]
    fn command_and_arguments_reject_nul() {
        assert!(build_shell_command("echo\0bad", &[]).is_err());
        assert!(build_shell_command("echo", &[OsString::from("bad\0arg")]).is_err());
        assert!(format_windows_shell_command("echo", &[OsString::from("bad\0arg")]).is_err());
    }

    #[test]
    fn git_posix_shell_invocation_rejects_nul_and_selects_shell() {
        assert!(git_posix_shell_invocation("printf ok\0").is_err());
        let (program, args) =
            git_posix_shell_invocation("printf '%s' \"$name\" > out").expect("build invocation");
        #[cfg(unix)]
        {
            assert_eq!(program, "sh");
            assert_eq!(args.first().map(String::as_str), Some("-c"));
            assert!(args.last().is_some_and(|script| script.contains("$name")));
        }
        #[cfg(windows)]
        {
            if std::path::Path::new(&program)
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("sh.exe"))
            {
                assert_eq!(args.first().map(String::as_str), Some("-c"));
                assert!(args.last().is_some_and(|script| script.contains("$name")));
            } else {
                assert_eq!(program, "cmd.exe");
                assert_eq!(
                    args.get(..3),
                    Some(&["/V:OFF".to_string(), "/S".to_string(), "/C".to_string()][..])
                );
                assert!(
                    args.last()
                        .is_some_and(|script| script.contains("chcp 65001>NUL &"))
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_command_output_decoder_handles_oem_and_acp_bytes() {
        // GBK bytes for "中文" (CP936, invalid UTF-8) and the Windows-1252
        // byte for "é" (also invalid UTF-8). Both must decode without the
        // U+FFFD replacement characters produced by from_utf8_lossy.
        assert_eq!(
            decode_windows_code_page(&[0xD6, 0xD0, 0xCE, 0xC4], 936).as_deref(),
            Some("中文")
        );
        assert_eq!(
            decode_windows_code_page(&[0xE9], 1252).as_deref(),
            Some("é")
        );
        assert_eq!(
            decode_windows_command_output("valid utf8 中文".as_bytes()),
            "valid utf8 中文"
        );
        let decoded_oem = decode_windows_command_output(&[0xE9]);
        assert!(!decoded_oem.contains('\u{FFFD}'));
    }
}

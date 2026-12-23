//! Shared Windows repository hook command planner (`MEM16-04` / `#1170`).

use std::path::{Path, PathBuf};

/// Windows hook invocation plan. `args` may end with a `cmd.exe /C` payload
/// that callers must append raw rather than via MSVCRT argument quoting.
#[cfg(target_os = "windows")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsHookCommand {
    pub program: String,
    pub args: Vec<String>,
}

#[cfg(target_os = "windows")]
impl WindowsHookCommand {
    /// Apply this plan to a `std::process::Command`, using `raw_arg` for a
    /// `cmd.exe /C` payload so inner quotes survive cmd's own parser.
    pub fn configure_std_command(&self, command: &mut std::process::Command) {
        use std::os::windows::process::CommandExt as _;

        if let Some(index) = windows_cmd_payload_arg_index(&self.program, &self.args) {
            command.args(&self.args[..index]);
            command.raw_arg(format!("\"{}\"", self.args[index]));
        } else {
            command.args(&self.args);
        }
    }
}

/// Build the Windows command used to execute a repository hook copy.
///
/// Supported forms are PowerShell scripts (`.ps1`), batch files (`.cmd` /
/// `.bat`), native binaries (`.exe`), and scripts with a `#!` shebang. Verbatim
/// `\\?\` path prefixes are removed before paths are handed to Windows shells.
#[cfg(target_os = "windows")]
pub fn windows_hook_command(
    hook_path: &Path,
    extra_args: &[String],
) -> Result<WindowsHookCommand, String> {
    windows_hook_command_with_resolver(hook_path, extra_args, resolve_windows_interpreter)
}

#[cfg(target_os = "windows")]
pub fn windows_hook_command_with_resolver<R>(
    hook_path: &Path,
    extra_args: &[String],
    resolve_interpreter: R,
) -> Result<WindowsHookCommand, String>
where
    R: Fn(&str) -> Option<PathBuf>,
{
    let normalized_hook = crate::utils::util::strip_verbatim_prefix(hook_path);
    let hook_program = normalized_hook
        .to_str()
        .ok_or_else(|| {
            format!(
                "hook path '{}' is not valid UTF-8",
                normalized_hook.display()
            )
        })?
        .to_string();
    let normalized_args: Vec<String> = extra_args
        .iter()
        .map(|arg| normalize_windows_dispatch_arg(arg))
        .collect();
    let extension = normalized_hook
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase());

    match extension.as_deref() {
        Some("ps1") => {
            // Repository hooks are user-authorized local code. Bypass keeps
            // Windows' default Restricted policy from blocking Libra's own
            // installed pre-commit.ps1 hook.
            let mut args = vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-ExecutionPolicy".to_string(),
                "Bypass".to_string(),
                "-File".to_string(),
                hook_program,
            ];
            args.extend(normalized_args);
            Ok(WindowsHookCommand {
                program: windows_powershell_program(),
                args,
            })
        }
        Some("cmd" | "bat") => {
            let batch_command = build_windows_cmd_batch_command(&hook_program, &normalized_args)?;
            Ok(WindowsHookCommand {
                program: windows_cmd_program(),
                args: vec![
                    "/V:OFF".to_string(),
                    "/S".to_string(),
                    "/C".to_string(),
                    batch_command,
                ],
            })
        }
        Some("exe") => Ok(WindowsHookCommand {
            program: hook_program,
            args: normalized_args,
        }),
        _ => {
            if let Some(shebang) = read_windows_shebang(&normalized_hook) {
                let interpreter = resolve_interpreter(&shebang.interpreter).ok_or_else(|| {
                    format!(
                        "Windows hook '{}' requires shebang interpreter '{}', which was not found on PATH or in Git for Windows",
                        normalized_hook.display(),
                        shebang.interpreter
                    )
                })?;
                let mut args = shebang.args;
                let hook_program = if is_posix_shell_interpreter(&shebang.interpreter) {
                    hook_program.replace('\\', "/")
                } else {
                    hook_program
                };
                args.push(hook_program);
                args.extend(normalized_args);
                let interpreter_program = interpreter.to_string_lossy().into_owned();
                let is_batch_interpreter = interpreter
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| {
                        extension.eq_ignore_ascii_case("cmd")
                            || extension.eq_ignore_ascii_case("bat")
                    });
                if is_batch_interpreter {
                    let batch_command =
                        build_windows_cmd_batch_command(&interpreter_program, &args)?;
                    return Ok(WindowsHookCommand {
                        program: windows_cmd_program(),
                        args: vec![
                            "/V:OFF".to_string(),
                            "/S".to_string(),
                            "/C".to_string(),
                            batch_command,
                        ],
                    });
                }
                return Ok(WindowsHookCommand {
                    program: interpreter_program,
                    args,
                });
            }
            Ok(WindowsHookCommand {
                program: hook_program,
                args: normalized_args,
            })
        }
    }
}

#[cfg(target_os = "windows")]
fn is_posix_shell_interpreter(interpreter: &str) -> bool {
    let lower = interpreter.to_ascii_lowercase();
    matches!(
        lower.strip_suffix(".exe").unwrap_or(lower.as_str()),
        "sh" | "bash" | "dash" | "zsh" | "ash" | "ksh"
    )
}

#[cfg(target_os = "windows")]
fn normalize_windows_dispatch_arg(arg: &str) -> String {
    crate::utils::shell_cmd::strip_windows_verbatim_prefix(arg)
}

#[cfg(target_os = "windows")]
fn windows_system_root() -> Option<PathBuf> {
    std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(target_os = "windows")]
fn windows_powershell_program() -> String {
    if let Some(root) = windows_system_root() {
        let candidate = root
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "powershell.exe".to_string()
}

#[cfg(target_os = "windows")]
fn windows_cmd_program() -> String {
    if let Some(comspec) = std::env::var_os("COMSPEC").filter(|value| !value.is_empty()) {
        return PathBuf::from(comspec).to_string_lossy().into_owned();
    }
    if let Some(root) = windows_system_root() {
        let candidate = root.join("System32").join("cmd.exe");
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "cmd.exe".to_string()
}

#[cfg(target_os = "windows")]
fn build_windows_cmd_batch_command(
    hook_program: &str,
    extra_args: &[String],
) -> Result<String, String> {
    let mut parts = Vec::with_capacity(1 + extra_args.len());
    parts.push(quote_windows_cmd_token(hook_program)?);
    for arg in extra_args {
        parts.push(quote_windows_cmd_token(arg)?);
    }
    Ok(parts.join(" "))
}

#[cfg(target_os = "windows")]
fn quote_windows_cmd_token(value: &str) -> Result<String, String> {
    crate::internal::config::escape_windows_cmd_arg(value)
        .map_err(|error| format!("failed to quote Windows hook argument: {error}"))
}

#[cfg(target_os = "windows")]
fn windows_cmd_payload_arg_index(program: &str, args: &[String]) -> Option<usize> {
    let is_cmd = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("cmd") || name.eq_ignore_ascii_case("cmd.exe")
        });
    if !is_cmd {
        return None;
    }
    args.iter()
        .enumerate()
        .find_map(|(index, arg)| {
            (arg.eq_ignore_ascii_case("/C") || arg.eq_ignore_ascii_case("/K")).then_some(index + 1)
        })
        .filter(|index| *index < args.len())
}

#[cfg(target_os = "windows")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsShebang {
    pub interpreter: String,
    pub args: Vec<String>,
}

#[cfg(target_os = "windows")]
fn read_windows_shebang(path: &Path) -> Option<WindowsShebang> {
    use std::{fs::File, io::Read};

    let mut file = File::open(path).ok()?;
    let mut buffer = [0u8; 512];
    let read = file.read(&mut buffer).ok()?;
    parse_windows_shebang(&buffer[..read])
}

/// Parse the first line of a script into its interpreter basename and optional
/// interpreter arguments. Supports direct shebangs (`#!/bin/sh`) and
/// `/usr/bin/env` forms, including `env -S` and leading `NAME=VALUE` entries.
#[cfg(target_os = "windows")]
pub fn parse_windows_shebang(bytes: &[u8]) -> Option<WindowsShebang> {
    let first_line = bytes.split(|byte| *byte == b'\n').next()?;
    let first_line = first_line.strip_suffix(b"\r").unwrap_or(first_line);
    let interpreter_line = first_line.strip_prefix(b"#!")?;
    let text = String::from_utf8_lossy(interpreter_line);
    let mut tokens = text.split_whitespace();
    let interpreter_path = tokens.next()?;
    let mut args: Vec<String> = tokens.map(str::to_string).collect();
    let mut interpreter = Path::new(interpreter_path)
        .file_name()?
        .to_string_lossy()
        .into_owned();

    if interpreter.eq_ignore_ascii_case("env") {
        let mut env_tokens = args.into_iter();
        let mut target = None;
        let mut target_args = Vec::new();
        for token in env_tokens.by_ref() {
            if token == "-S" || token == "--" || token.starts_with('-') || token.contains('=') {
                continue;
            }
            target = Some(token);
            break;
        }
        let target = target?;
        target_args.extend(env_tokens);
        interpreter = Path::new(&target)
            .file_name()?
            .to_string_lossy()
            .into_owned();
        args = target_args;
    }

    Some(WindowsShebang { interpreter, args })
}

#[cfg(target_os = "windows")]
fn resolve_windows_interpreter(name: &str) -> Option<PathBuf> {
    let lower = name.to_ascii_lowercase();
    let aliases: &[&str] = match lower.as_str() {
        "sh" | "sh.exe" => &["sh.exe", "sh"],
        "bash" | "bash.exe" => &["bash.exe", "bash"],
        "python3" | "python3.exe" => &["python.exe", "python3.exe", "python", "python3"],
        "python" | "python.exe" => &["python.exe", "python3.exe", "python", "python3"],
        _ => &[],
    };

    if matches!(lower.as_str(), "sh" | "sh.exe")
        && let Some(git_sh) = find_git_for_windows_script_host("sh.exe")
    {
        return Some(git_sh);
    }
    if matches!(lower.as_str(), "bash" | "bash.exe")
        && let Some(git_bash) = find_git_for_windows_script_host("bash.exe")
    {
        return Some(git_bash);
    }

    if !aliases.is_empty() {
        for alias in aliases {
            if let Some(found) = find_windows_program_on_path(alias) {
                return Some(found);
            }
        }
        return None;
    }

    find_windows_program_on_path(name)
}

#[cfg(target_os = "windows")]
pub(crate) fn find_windows_program_on_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let path_ext = std::env::var_os("PATHEXT")
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
    let extensions: Vec<String> = path_ext
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(str::to_string)
        .collect();

    for directory in std::env::split_paths(&path_var) {
        let direct = directory.join(program);
        if direct.is_file() {
            return Some(direct);
        }
        if Path::new(program).extension().is_none() {
            for extension in &extensions {
                let candidate = directory.join(format!("{program}{extension}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
pub(crate) fn find_git_for_windows_script_host(executable_name: &str) -> Option<PathBuf> {
    let mut roots = Vec::new();
    for variable in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Some(root) = std::env::var_os(variable).filter(|value| !value.is_empty()) {
            roots.push(PathBuf::from(root).join("Git"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty()) {
        roots.push(PathBuf::from(local).join("Programs").join("Git"));
    }
    if let Some(git) =
        find_windows_program_on_path("git.exe").or_else(|| find_windows_program_on_path("git"))
        && let Some(cmd_dir) = git.parent()
        && cmd_dir
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("cmd"))
        && let Some(root) = cmd_dir.parent()
    {
        roots.push(root.to_path_buf());
    }
    roots.push(PathBuf::from(r"C:\Program Files\Git"));
    roots.push(PathBuf::from(r"C:\Program Files (x86)\Git"));

    for root in roots {
        for relative in ["bin", "usr/bin"] {
            let candidate = root.join(relative).join(executable_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

//! Safe command-line tokenization and Windows executable resolution helpers.

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
};

/// Split a Windows command line using the MSVCRT/`CommandLineToArgvW`
/// backslash-and-quote rules.
///
/// Backslashes are literal unless they immediately precede a double quote, so
/// native paths such as `C:\Program Files\OpenSSH\ssh.exe` survive unchanged.
/// The input is rejected when it contains NUL, CR, LF, or an unterminated quote.
pub fn split_windows_command_line(input: &str) -> Result<Vec<String>, String> {
    if input.contains(['\0', '\r', '\n']) {
        return Err("command line contains an unsupported control character".to_string());
    }
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut in_token = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                in_token = true;
            }
            '\\' => {
                let mut backslashes = 1usize;
                while chars.peek() == Some(&'\\') {
                    chars.next();
                    backslashes += 1;
                }
                if chars.peek() == Some(&'"') {
                    for _ in 0..backslashes / 2 {
                        current.push('\\');
                    }
                    if backslashes % 2 == 1 {
                        current.push('"');
                        chars.next();
                    }
                    in_token = true;
                } else {
                    for _ in 0..backslashes {
                        current.push('\\');
                    }
                    in_token = true;
                }
            }
            ' ' | '\t' if !in_quotes => {
                if in_token {
                    args.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            other => {
                current.push(other);
                in_token = true;
            }
        }
    }
    if in_quotes {
        return Err("unterminated double quote".to_string());
    }
    if in_token {
        args.push(current);
    }
    Ok(args)
}

/// Resolve a Windows command name through `PATH` and `PATHEXT`.
///
/// An explicit path (containing a separator or drive prefix) is checked
/// directly; a bare name is searched in each `PATH` entry in order. Extension
/// matching follows `PATHEXT` order and is case-insensitive.
pub fn resolve_windows_executable(program: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH");
    let pathext_var = env::var_os("PATHEXT");
    resolve_windows_executable_with(program, path_var.as_deref(), pathext_var.as_deref())
}

/// Resolve a Windows command (possibly an `OsString`) through `PATH`/`PATHEXT`,
/// preserving the original value when no executable file is found.
#[cfg(windows)]
pub fn resolve_windows_executable_os(program: &OsStr) -> OsString {
    program
        .to_str()
        .and_then(resolve_windows_executable)
        .map(PathBuf::into_os_string)
        .unwrap_or_else(|| program.to_os_string())
}

/// Whether `path` has an extension listed in Windows `PATHEXT` (falling back
/// to `.COM;.EXE;.BAT;.CMD`). Callers additionally require a regular file.
pub fn has_windows_executable_extension(path: &Path) -> bool {
    has_windows_executable_extension_with(path, env::var_os("PATHEXT").as_deref())
}

fn has_windows_executable_extension_with(path: &Path, pathext_var: Option<&OsStr>) -> bool {
    let Some(extension) = path.extension().and_then(OsStr::to_str) else {
        return false;
    };
    let extension = format!(".{extension}");
    parse_pathext(pathext_var)
        .iter()
        .any(|candidate| candidate.to_string_lossy().eq_ignore_ascii_case(&extension))
}

fn resolve_windows_executable_with(
    program: &str,
    path_var: Option<&OsStr>,
    pathext_var: Option<&OsStr>,
) -> Option<PathBuf> {
    let program = program.trim();
    if program.is_empty() {
        return None;
    }
    let program = strip_matching_outer_quotes(program);
    let has_separator = program.contains(['/', '\\'])
        || program
            .as_bytes()
            .get(1)
            .is_some_and(|separator| *separator == b':');
    let bases: Vec<PathBuf> = if has_separator {
        vec![PathBuf::from(program)]
    } else {
        let path_var = path_var?.to_string_lossy();
        path_var
            .split(';')
            .map(str::trim)
            .map(strip_matching_outer_quotes)
            .filter(|entry| !entry.is_empty())
            .map(PathBuf::from)
            .map(|directory| directory.join(program))
            .collect()
    };
    if bases.is_empty() {
        return None;
    }

    let extensions = parse_pathext(pathext_var);
    let has_extension = Path::new(program).extension().is_some();
    for base in bases {
        if has_extension {
            if let Some(found) = find_file_case_insensitive(&base) {
                return Some(found);
            }
            continue;
        }
        for extension in &extensions {
            let mut candidate = base.as_os_str().to_os_string();
            candidate.push(extension);
            if let Some(found) = find_file_case_insensitive(Path::new(&candidate)) {
                return Some(found);
            }
        }
        if let Some(found) = find_file_case_insensitive(&base) {
            return Some(found);
        }
    }
    None
}

fn strip_matching_outer_quotes(value: &str) -> &str {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

fn parse_pathext(raw: Option<&OsStr>) -> Vec<OsString> {
    let mut extensions = Vec::new();
    if let Some(raw) = raw {
        for extension in raw.to_string_lossy().split(';') {
            let extension = extension.trim();
            if extension.is_empty() {
                continue;
            }
            let mut normalized = OsString::new();
            if !extension.starts_with('.') {
                normalized.push(".");
            }
            normalized.push(extension);
            extensions.push(normalized);
        }
    }
    if extensions.is_empty() {
        return vec![".COM", ".EXE", ".BAT", ".CMD"]
            .into_iter()
            .map(OsString::from)
            .collect();
    }
    extensions
}

fn find_file_case_insensitive(candidate: &Path) -> Option<PathBuf> {
    let name = candidate.file_name()?.to_str()?;
    let parent = candidate
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            if !entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(name)
            {
                continue;
            }
            if entry.file_type().is_ok_and(|file_type| file_type.is_file()) {
                return Some(entry.path());
            }
        }
    }
    candidate.is_file().then(|| candidate.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_command_line_preserves_quoted_paths_and_user_known_hosts() {
        let parsed = split_windows_command_line(
            r#""C:\Program Files\OpenSSH\ssh.exe" -v -o "UserKnownHostsFile=C:\Users\Jane Doe\.ssh\known_hosts""#,
        )
        .expect("quoted Windows command must parse");
        assert_eq!(
            parsed,
            vec![
                r"C:\Program Files\OpenSSH\ssh.exe",
                "-v",
                "-o",
                r"UserKnownHostsFile=C:\Users\Jane Doe\.ssh\known_hosts",
            ]
        );
    }

    #[test]
    fn windows_command_line_preserves_unquoted_backslashes_and_empty_args() {
        let parsed = split_windows_command_line(r#"C:\Users\Jane\tool.exe "" --flag"#)
            .expect("unquoted backslashes and empty quoted arg must parse");
        assert_eq!(parsed, vec![r"C:\Users\Jane\tool.exe", "", "--flag"]);
        assert!(split_windows_command_line("\"unterminated").is_err());
        assert!(split_windows_command_line("bad\ncommand").is_err());
    }

    #[test]
    fn resolve_windows_executable_honors_pathext_order_and_case() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("more.exe");
        fs::write(&exe, b"fixture").expect("write executable fixture");
        let path_var = OsString::from(dir.path().as_os_str());
        let resolved = resolve_windows_executable_with(
            "more",
            Some(path_var.as_os_str()),
            Some(OsStr::new(".COM;.EXE;.BAT;.CMD")),
        )
        .expect("PATHEXT should find more.exe");
        assert_eq!(
            resolved.file_name().and_then(OsStr::to_str),
            Some("more.exe")
        );
    }

    #[test]
    fn resolve_windows_executable_accepts_explicit_path_with_spaces() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spaced = dir.path().join("pager tools");
        fs::create_dir_all(&spaced).expect("create spaced directory");
        let exe = spaced.join("custom.exe");
        fs::write(&exe, b"fixture").expect("write executable fixture");
        let program = exe.to_string_lossy().into_owned();
        let resolved = resolve_windows_executable_with(&program, None, Some(OsStr::new(".EXE")))
            .expect("explicit path should resolve");
        assert_eq!(resolved, exe);
    }

    #[test]
    fn windows_executable_extension_check_follows_pathext() {
        let pathext = Some(OsStr::new(".EXE;.CMD"));
        assert!(has_windows_executable_extension_with(
            Path::new("libra.exe"),
            pathext
        ));
        assert!(has_windows_executable_extension_with(
            Path::new("shim.CMD"),
            pathext
        ));
        assert!(!has_windows_executable_extension_with(
            Path::new("script.sh"),
            pathext
        ));
        assert!(!has_windows_executable_extension_with(
            Path::new("README"),
            pathext
        ));
    }
}

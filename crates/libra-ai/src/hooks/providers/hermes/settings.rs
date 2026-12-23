//! Libra-owned Hermes capture plugin.
//!
//! Install, update, and remove rewrite a Libra-owned file only when it
//! contains the `libra capture` marker and its bytes match the recorded
//! sha256. A drifted owned file stays as it is. An existing user-owned
//! `config.yaml` is updated incrementally: only the plugin id is added to or
//! removed from `plugins.enabled`, every other byte stays as written.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use semver::Version;
use sha2::{Digest, Sha256};

use super::super::super::provider::ProviderInstallOptions;

pub const LIBRA_CAPTURE_MARKER: &str = "libra capture";
pub const MIN_HERMES_VERSION: Version = Version::new(0, 22, 5);
const PLUGIN_ID: &str = "libra-hermes-capture";
const HASH_NAME: &str = "libra-capture.sha256";
const CONFIG_HASH_NAME: &str = "libra-capture-config.sha256";
const PLUGIN_FILES: [&str; 2] = ["plugin.yaml", "__init__.py"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HermesEnableGate {
    Install,
    SkipBare,
    RefuseExplicit,
}

/// `bare` is `libra agent enable` with no agent name. A missing or
/// unmatched Hermes binary skips that roster entry. An explicit request
/// refuses before any file is written.
pub fn hermes_enable_gate(bare: bool, runtime_ready: bool) -> HermesEnableGate {
    if runtime_ready {
        HermesEnableGate::Install
    } else if bare {
        HermesEnableGate::SkipBare
    } else {
        HermesEnableGate::RefuseExplicit
    }
}

pub fn hermes_version_text_is_supported(text: &str) -> bool {
    text.lines()
        .find_map(|line| line.trim().strip_prefix("Hermes Agent v"))
        .and_then(|banner| banner.split_whitespace().next())
        .and_then(|token| Version::parse(token).ok())
        .is_some_and(|version| version.cmp_precedence(&MIN_HERMES_VERSION).is_ge())
}

/// Check the minimum Hermes version on `PATH`. `--version` is answered before
/// Hermes reads config, so this does not open a profile database. The
/// probe clears `HERMES_HOME` because a new profile has no dependency
/// environment and would make the version command fail closed.
pub fn hermes_runtime_is_supported() -> bool {
    let Some(mut command) = hermes_version_command() else {
        return false;
    };
    let output = command.env_remove("HERMES_HOME").output();
    let Ok(output) = output else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let err = String::from_utf8_lossy(&output.stderr);
    hermes_version_text_is_supported(&format!("{text}\n{err}"))
}

#[cfg(not(windows))]
fn hermes_version_command() -> Option<Command> {
    let mut command = Command::new("hermes");
    command.arg("--version");
    Some(command)
}

#[cfg(windows)]
fn windows_hermes_cmd_program() -> PathBuf {
    std::env::var_os("COMSPEC")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("SystemRoot")
                .or_else(|| std::env::var_os("WINDIR"))
                .filter(|value| !value.is_empty())
                .map(|root| Path::new(&root).join("System32").join("cmd.exe"))
        })
        .filter(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from("cmd.exe"))
}

#[cfg(windows)]
fn find_windows_hermes_program() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let raw_extensions = std::env::var("PATHEXT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
    let extensions: Vec<String> = raw_extensions
        .split(';')
        .map(str::trim)
        .filter(|extension| !extension.is_empty())
        .map(|extension| {
            if extension.starts_with('.') {
                extension.to_string()
            } else {
                format!(".{extension}")
            }
        })
        .collect();
    for directory in std::env::split_paths(&path) {
        if directory.as_os_str().is_empty() {
            continue;
        }
        for extension in &extensions {
            let candidate = directory.join(format!("hermes{extension}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        let direct = directory.join("hermes");
        if direct.is_file() {
            return Some(direct);
        }
    }
    None
}

#[cfg(windows)]
fn hermes_version_command() -> Option<Command> {
    use std::{ffi::OsString, os::windows::process::CommandExt as _};

    let program = crate::utils::util::strip_verbatim_prefix(&find_windows_hermes_program()?);
    let is_batch = program
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
        });
    let mut command = if is_batch {
        let program_text = program.to_str()?;
        let escaped_program = crate::utils::shell_cmd::escape_windows_cmd_arg(program_text).ok()?;
        let version_arg = [OsString::from("--version")];
        let batch_command =
            crate::utils::shell_cmd::format_windows_shell_command(&escaped_program, &version_arg)
                .ok()?;
        let mut command = Command::new(windows_hermes_cmd_program());
        command
            .arg("/V:OFF")
            .arg("/S")
            .arg("/C")
            .raw_arg(format!("\"{batch_command}\""));
        command
    } else {
        let mut command = Command::new(program);
        command.arg("--version");
        command
    };
    command.creation_flags(crate::windows_job::CREATE_NO_WINDOW);
    Some(command)
}

pub fn install_hermes_hooks(options: &ProviderInstallOptions) -> Result<()> {
    let home = hermes_home_dir()
        .context("Hermes home is not an absolute directory. Set HERMES_HOME to an absolute path")?;
    let binary = options
        .binary_path
        .clone()
        .filter(|path| !path.trim().is_empty())
        .unwrap_or_else(|| "libra".to_string());
    install_owned_hermes_capture(&home, &binary)
}

pub fn uninstall_hermes_hooks() -> Result<()> {
    let Some(home) = hermes_home_dir() else {
        return Ok(());
    };
    remove_owned_hermes_capture(&home)
}

pub fn hermes_hooks_are_installed() -> Result<bool> {
    let Some(home) = hermes_home_dir() else {
        return Ok(false);
    };
    hermes_capture_is_installed(&home)
}

pub fn install_owned_hermes_capture(home: &Path, binary: &str) -> Result<()> {
    if binary.trim().is_empty() {
        bail!("hermes capture needs the path of the libra binary");
    }
    let plugin_dir = home.join("plugins").join(PLUGIN_ID);
    let files = canonical_plugin_files(binary)?;
    ensure_plugin_slot(&plugin_dir, &files)?;
    fs::create_dir_all(&plugin_dir).with_context(|| {
        format!(
            "failed to create the Hermes capture plugin directory {}",
            plugin_dir.display()
        )
    })?;
    for (name, bytes) in &files {
        atomic_write(&plugin_dir.join(name), bytes)?;
    }
    atomic_write(&plugin_dir.join(HASH_NAME), &hash_record(&files))?;
    install_owned_config(home)?;
    Ok(())
}

pub fn remove_owned_hermes_capture(home: &Path) -> Result<()> {
    let plugin_dir = home.join("plugins").join(PLUGIN_ID);
    if plugin_dir.is_dir() {
        let files = read_plugin_files(&plugin_dir)?;
        if files_are_owned(&plugin_dir, &files)? {
            for name in PLUGIN_FILES {
                let path = plugin_dir.join(name);
                if path.is_file() {
                    fs::remove_file(&path).with_context(|| {
                        format!(
                            "failed to remove the owned Hermes capture file {}",
                            path.display()
                        )
                    })?;
                }
            }
            let hash_path = plugin_dir.join(HASH_NAME);
            if hash_path.is_file() {
                fs::remove_file(&hash_path)
                    .with_context(|| format!("failed to remove {}", hash_path.display()))?;
            }
            let _ = fs::remove_dir(&plugin_dir);
        }
    }
    remove_owned_config(home)?;
    Ok(())
}

pub fn hermes_capture_is_installed(home: &Path) -> Result<bool> {
    let plugin_dir = home.join("plugins").join(PLUGIN_ID);
    if !plugin_dir.is_dir() {
        return Ok(false);
    }
    let files = read_plugin_files(&plugin_dir)?;
    files_are_owned(&plugin_dir, &files)
}

fn hermes_home_dir() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os("HERMES_HOME") {
        let path = PathBuf::from(value);
        return path.is_absolute().then_some(path);
    }
    crate::utils::util::home_dir().map(|home| home.join(".hermes"))
}

fn canonical_plugin_files(binary: &str) -> Result<Vec<(String, Vec<u8>)>> {
    let binary_literal =
        serde_json::to_string(binary).context("the libra binary path is not valid Unicode")?;
    if !PLUGIN_INIT.contains("\"__LIBRA_BINARY__\"") {
        anyhow::bail!("hermes observer template is missing the binary placeholder");
    }
    let init = PLUGIN_INIT.replacen("\"__LIBRA_BINARY__\"", &binary_literal, 1);
    Ok(vec![
        ("plugin.yaml".to_string(), PLUGIN_YAML.as_bytes().to_vec()),
        ("__init__.py".to_string(), init.into_bytes()),
    ])
}

fn ensure_plugin_slot(plugin_dir: &Path, next: &[(String, Vec<u8>)]) -> Result<()> {
    if plugin_dir.symlink_metadata().is_ok() && !plugin_dir.is_dir() {
        bail!(
            "hermes capture path {} is not a directory and was left unchanged",
            plugin_dir.display()
        );
    }
    if !plugin_dir.is_dir() {
        return Ok(());
    }
    for (name, _) in next {
        let path = plugin_dir.join(name);
        if !path.exists() {
            continue;
        }
        if path
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink())
            || !path.is_file()
        {
            bail!(
                "hermes capture file {} is not a regular file and was left unchanged",
                path.display()
            );
        }
        let bytes =
            fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
        if !bytes_have_marker(&bytes) {
            bail!(
                "hermes capture file {} is not a libra-owned asset and was left unchanged",
                path.display()
            );
        }
    }
    let current = read_plugin_files(plugin_dir)?;
    if !current.is_empty() && !files_are_owned(plugin_dir, &current)? {
        bail!(
            "hermes capture files in {} have drifted and were left unchanged",
            plugin_dir.display()
        );
    }
    Ok(())
}

fn read_plugin_files(plugin_dir: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut files = Vec::new();
    for name in PLUGIN_FILES {
        let path = plugin_dir.join(name);
        if path.is_file() {
            let bytes =
                fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
            files.push((name.to_string(), bytes));
        }
    }
    Ok(files)
}

fn files_are_owned(plugin_dir: &Path, files: &[(String, Vec<u8>)]) -> Result<bool> {
    if files.len() != PLUGIN_FILES.len() {
        return Ok(false);
    }
    if files.iter().any(|(_, bytes)| !bytes_have_marker(bytes)) {
        return Ok(false);
    }
    let recorded = fs::read_to_string(plugin_dir.join(HASH_NAME)).unwrap_or_default();
    Ok(recorded == String::from_utf8_lossy(&hash_record(files)))
}

fn install_owned_config(home: &Path) -> Result<()> {
    let path = home.join("config.yaml");
    let next = owned_config_bytes();
    if !path.exists() {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        atomic_write(&path, &next)?;
        atomic_write(&home.join(CONFIG_HASH_NAME), &hash_line(&next))?;
        return Ok(());
    }
    if path
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_symlink())
        || !path.is_file()
    {
        bail!(
            "hermes config {} is not a regular file and was left unchanged",
            path.display()
        );
    }
    let current = fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
    if bytes_have_marker(&current) {
        let recorded = fs::read(home.join(CONFIG_HASH_NAME)).unwrap_or_default();
        if recorded != hash_line(&current) {
            // The profile config grew past the owned bytes. Leave it in place.
            return Ok(());
        }
        atomic_write(&path, &next)?;
        atomic_write(&home.join(CONFIG_HASH_NAME), &hash_line(&next))?;
        return Ok(());
    }
    // A user-owned config is updated incrementally: only the owned plugin id
    // is added to plugins.enabled, every other byte stays as written.
    let Ok(text) = std::str::from_utf8(&current) else {
        return Ok(());
    };
    if let Some(updated) = ensure_plugin_enabled_yaml(text, PLUGIN_ID)? {
        atomic_write(&path, updated.as_bytes())?;
    }
    Ok(())
}

fn remove_owned_config(home: &Path) -> Result<()> {
    let path = home.join("config.yaml");
    if !path.is_file() {
        return Ok(());
    }
    let current = fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
    if bytes_have_marker(&current) {
        let recorded = fs::read(home.join(CONFIG_HASH_NAME)).unwrap_or_default();
        if recorded != hash_line(&current) {
            return Ok(());
        }
        fs::remove_file(&path).with_context(|| {
            format!(
                "failed to remove the owned Hermes config {}",
                path.display()
            )
        })?;
        let hash_path = home.join(CONFIG_HASH_NAME);
        if hash_path.is_file() {
            fs::remove_file(&hash_path)
                .with_context(|| format!("failed to remove {}", hash_path.display()))?;
        }
        return Ok(());
    }
    let Ok(text) = std::str::from_utf8(&current) else {
        return Ok(());
    };
    if let Some(updated) = remove_plugin_enabled_yaml(text, PLUGIN_ID)? {
        atomic_write(&path, updated.as_bytes())?;
    }
    Ok(())
}

/// Add `plugin` to the top-level `plugins.enabled` list of a user-owned
/// `config.yaml` without re-serializing the document. Every line that does
/// not have to change keeps its exact bytes.
fn ensure_plugin_enabled_yaml(text: &str, plugin: &str) -> Result<Option<String>> {
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let Some(plugins_index) = find_top_level_mapping_line(&lines, "plugins") else {
        let separator = if text.is_empty() || text.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        return Ok(Some(format!(
            "{text}{separator}plugins:\n  enabled:\n    - {plugin}\n"
        )));
    };
    let block_end = yaml_block_end(&lines, plugins_index);
    let inline = yaml_strip_comment(yaml_inline_value(&lines[plugins_index]));
    if !inline.is_empty() {
        if matches!(inline, "{}" | "null" | "~") {
            let cr = line_cr(&lines[plugins_index]);
            let indent = yaml_indent(yaml_line_body(&lines[plugins_index]));
            lines[plugins_index] = format!("{}plugins:{cr}", " ".repeat(indent));
            let child_indent = indent + CONFIG_INDENT_STEP;
            lines.insert(
                plugins_index + 1,
                format!("{}enabled:{cr}", " ".repeat(child_indent)),
            );
            lines.insert(
                plugins_index + 2,
                format!(
                    "{}- {plugin}{cr}",
                    " ".repeat(child_indent + CONFIG_INDENT_STEP)
                ),
            );
            return Ok(Some(lines.join("\n")));
        }
        bail!(
            "hermes config plugins is not a block mapping; add {plugin} to plugins.enabled manually"
        );
    }
    let Some(enabled_index) =
        find_child_mapping_line(&lines, plugins_index + 1, block_end, "enabled")
    else {
        let child_indent = child_mapping_indent(&lines, plugins_index + 1, block_end)
            .unwrap_or(CONFIG_INDENT_STEP);
        let insert_at = last_content_line(&lines, plugins_index + 1, block_end)
            .map(|index| index + 1)
            .unwrap_or(plugins_index + 1);
        let cr = line_cr(&lines[plugins_index]);
        lines.insert(
            insert_at,
            format!("{}enabled:{cr}", " ".repeat(child_indent)),
        );
        lines.insert(
            insert_at + 1,
            format!(
                "{}- {plugin}{cr}",
                " ".repeat(child_indent + CONFIG_INDENT_STEP)
            ),
        );
        return Ok(Some(lines.join("\n")));
    };
    let key_indent = yaml_indent(yaml_line_body(&lines[enabled_index]));
    let raw_rest = yaml_inline_after_colon(yaml_line_body(&lines[enabled_index]));
    let rest = yaml_strip_comment(raw_rest);
    if let Some(inner) = raw_rest.strip_prefix('[') {
        let Some(close) = inner.rfind(']') else {
            bail!("hermes config plugins.enabled is not a closed YAML list; add {plugin} manually");
        };
        let inner_raw = &inner[..close];
        let tail = &inner[close + 1..];
        if yaml_flow_list_items(inner_raw)
            .iter()
            .any(|item| item == plugin)
        {
            return Ok(None);
        }
        let trimmed = inner_raw.trim_end();
        let updated_inner = if trimmed.trim().is_empty() {
            plugin.to_string()
        } else if trimmed.ends_with(',') {
            format!("{trimmed} {plugin}")
        } else {
            format!("{trimmed}, {plugin}")
        };
        let cr = line_cr(&lines[enabled_index]);
        let body = yaml_line_body(&lines[enabled_index]);
        let head = body.find(':').map(|colon| &body[..=colon]).unwrap_or(body);
        lines[enabled_index] = format!("{head} [{updated_inner}]{tail}{cr}");
        return Ok(Some(lines.join("\n")));
    }
    if matches!(rest, "null" | "~") {
        let cr = line_cr(&lines[enabled_index]);
        let body = yaml_line_body(&lines[enabled_index]);
        let head = body.find(':').map(|colon| &body[..=colon]).unwrap_or(body);
        lines[enabled_index] = format!("{head} [{plugin}]{cr}");
        return Ok(Some(lines.join("\n")));
    }
    if !rest.is_empty() {
        bail!("hermes config plugins.enabled is not a YAML list; add {plugin} manually");
    }
    let scan = find_sequence(
        lines.as_slice(),
        enabled_index + 1,
        block_end,
        key_indent,
        plugin,
    );
    if scan.contains {
        return Ok(None);
    }
    let insert_at = scan
        .last_index
        .map(|index| index + 1)
        .unwrap_or(enabled_index + 1);
    let indent = scan.item_indent.unwrap_or(key_indent + CONFIG_INDENT_STEP);
    let cr = line_cr(&lines[enabled_index]);
    lines.insert(insert_at, format!("{}- {plugin}{cr}", " ".repeat(indent)));
    Ok(Some(lines.join("\n")))
}

/// Remove only `plugin` from a user-owned `plugins.enabled` list, leaving all
/// other keys, comments, and formatting intact. Owned configs are deleted as
/// a whole by [`remove_owned_config`] before this helper is reached.
fn remove_plugin_enabled_yaml(text: &str, plugin: &str) -> Result<Option<String>> {
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let Some(plugins_index) = find_top_level_mapping_line(&lines, "plugins") else {
        return Ok(None);
    };
    let block_end = yaml_block_end(&lines, plugins_index);
    let inline = yaml_strip_comment(yaml_inline_value(&lines[plugins_index]));
    if !inline.is_empty() {
        if matches!(inline, "{}" | "null" | "~") {
            return Ok(None);
        }
        bail!(
            "hermes config plugins is not a block mapping; remove {plugin} from plugins.enabled manually"
        );
    }
    let Some(enabled_index) =
        find_child_mapping_line(&lines, plugins_index + 1, block_end, "enabled")
    else {
        return Ok(None);
    };
    let key_indent = yaml_indent(yaml_line_body(&lines[enabled_index]));
    let raw_rest = yaml_inline_after_colon(yaml_line_body(&lines[enabled_index]));
    let rest = yaml_strip_comment(raw_rest);
    if let Some(inner) = raw_rest.strip_prefix('[') {
        let Some(close) = inner.rfind(']') else {
            bail!(
                "hermes config plugins.enabled is not a closed YAML list; remove {plugin} manually"
            );
        };
        let existing = yaml_flow_list_items(&inner[..close]);
        let kept: Vec<String> = existing
            .iter()
            .filter(|item| item.as_str() != plugin)
            .cloned()
            .collect();
        if kept.len() == existing.len() {
            return Ok(None);
        }
        let tail = &inner[close + 1..];
        let cr = line_cr(&lines[enabled_index]);
        let body = yaml_line_body(&lines[enabled_index]);
        let head = body.find(':').map(|colon| &body[..=colon]).unwrap_or(body);
        lines[enabled_index] = format!("{head} [{}]{tail}{cr}", kept.join(", "));
        return Ok(Some(lines.join("\n")));
    }
    if matches!(rest, "null" | "~") || !rest.is_empty() {
        return Ok(None);
    }
    let scan = find_sequence(
        lines.as_slice(),
        enabled_index + 1,
        block_end,
        key_indent,
        plugin,
    );
    let Some(remove_index) = scan.plugin_index else {
        return Ok(None);
    };
    lines.remove(remove_index);
    Ok(Some(lines.join("\n")))
}

const CONFIG_INDENT_STEP: usize = 2;

struct SequenceScan {
    contains: bool,
    plugin_index: Option<usize>,
    last_index: Option<usize>,
    item_indent: Option<usize>,
}

fn find_sequence(
    lines: &[String],
    start: usize,
    end: usize,
    key_indent: usize,
    plugin: &str,
) -> SequenceScan {
    let mut scan = SequenceScan {
        contains: false,
        plugin_index: None,
        last_index: None,
        item_indent: None,
    };
    let mut index = start;
    while index < end {
        let body = yaml_line_body(&lines[index]);
        if yaml_is_blank_or_comment(body) {
            index += 1;
            continue;
        }
        let indent = yaml_indent(body);
        if indent < key_indent {
            break;
        }
        if let Some((item_indent, value)) = yaml_sequence_item(&lines[index]) {
            if item_indent < key_indent {
                break;
            }
            scan.item_indent.get_or_insert(item_indent);
            if value == plugin {
                scan.contains = true;
                scan.plugin_index = Some(index);
            }
            scan.last_index = Some(index);
            index += 1;
            continue;
        }
        if indent == key_indent {
            break;
        }
        if scan.last_index.is_some() {
            // A nested continuation line belongs to the previous list item.
            scan.last_index = Some(index);
            index += 1;
            continue;
        }
        break;
    }
    scan
}

fn line_cr(line: &str) -> &'static str {
    if line.ends_with('\r') { "\r" } else { "" }
}

fn yaml_line_body(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

fn yaml_indent(line: &str) -> usize {
    line.chars()
        .take_while(|character| *character == ' ' || *character == '\t')
        .count()
}

fn yaml_is_blank_or_comment(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with('#')
}

fn yaml_inline_after_colon(line: &str) -> &str {
    let trimmed = line.trim_start();
    match trimmed.split_once(':') {
        Some((_, rest)) => rest.trim_start(),
        None => "",
    }
}

fn yaml_inline_value(line: &str) -> &str {
    yaml_inline_after_colon(line).trim_end()
}

fn yaml_strip_comment(value: &str) -> &str {
    let mut single = false;
    let mut double = false;
    for (index, character) in value.char_indices() {
        match character {
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            '#' if !single
                && !double
                && value[..index]
                    .chars()
                    .next_back()
                    .is_none_or(|previous| previous.is_whitespace()) =>
            {
                return value[..index].trim_end();
            }
            _ => {}
        }
    }
    value.trim_end()
}

fn unquote_yaml_scalar(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|inner| inner.strip_suffix('\''))
        })
        .unwrap_or(value)
}

fn yaml_sequence_item(line: &str) -> Option<(usize, &str)> {
    let body = yaml_line_body(line);
    let indent = yaml_indent(body);
    let rest = body.trim_start();
    if rest.trim_end() == "-" {
        return Some((indent, ""));
    }
    let item = rest.strip_prefix("- ")?;
    let value = unquote_yaml_scalar(yaml_strip_comment(item).trim());
    Some((indent, value))
}

fn yaml_flow_list_items(inner: &str) -> Vec<String> {
    inner
        .split(',')
        .map(|item| yaml_strip_comment(item).trim())
        .map(unquote_yaml_scalar)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

fn find_top_level_mapping_line(lines: &[String], key: &str) -> Option<usize> {
    lines.iter().enumerate().find_map(|(index, line)| {
        let body = yaml_line_body(line);
        if yaml_indent(body) != 0 {
            return None;
        }
        let trimmed = body.trim_start();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            return None;
        }
        let rest = trimmed.strip_prefix(key)?.strip_prefix(':')?;
        (rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with('#'))
            .then_some(index)
    })
}

fn yaml_block_end(lines: &[String], key_line: usize) -> usize {
    let mut end = key_line + 1;
    while end < lines.len() {
        let body = yaml_line_body(&lines[end]);
        if yaml_indent(body) == 0 && !yaml_is_blank_or_comment(body) {
            break;
        }
        end += 1;
    }
    while end > key_line + 1 {
        let body = yaml_line_body(&lines[end - 1]);
        if yaml_is_blank_or_comment(body) && yaml_indent(body) == 0 {
            end -= 1;
        } else {
            break;
        }
    }
    end
}

fn find_child_mapping_line(lines: &[String], start: usize, end: usize, key: &str) -> Option<usize> {
    for (index, line) in lines.iter().enumerate().take(end).skip(start) {
        let body = yaml_line_body(line);
        let indent = yaml_indent(body);
        if indent == 0 {
            continue;
        }
        let trimmed = body.trim_start();
        if trimmed.starts_with('#') || trimmed.starts_with('-') {
            continue;
        }
        if let Some((child, _)) = trimmed.split_once(':')
            && child.trim_end() == key
        {
            return Some(index);
        }
    }
    None
}

fn child_mapping_indent(lines: &[String], start: usize, end: usize) -> Option<usize> {
    lines
        .iter()
        .take(end)
        .skip(start)
        .map(|line| yaml_line_body(line))
        .filter(|body| !yaml_is_blank_or_comment(body))
        .map(yaml_indent)
        .filter(|indent| *indent > 0)
        .min()
}

fn last_content_line(lines: &[String], start: usize, end: usize) -> Option<usize> {
    let mut index = end;
    while index > start {
        index -= 1;
        if !yaml_is_blank_or_comment(yaml_line_body(&lines[index])) {
            return Some(index);
        }
    }
    None
}

fn owned_config_bytes() -> Vec<u8> {
    // Hermes v1.0.2 treats an unstamped config.yaml as pre-v12 and refuses to
    // migrate it, so a Libra-created config carries the support-floor stamp.
    format!(
        "# {LIBRA_CAPTURE_MARKER}\n_config_version: 12\nplugins:\n  enabled:\n    - {PLUGIN_ID}\n"
    )
    .into_bytes()
}

fn bytes_have_marker(bytes: &[u8]) -> bool {
    let needle = LIBRA_CAPTURE_MARKER.as_bytes();
    bytes.windows(needle.len()).any(|window| window == needle)
}

fn hash_record(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, bytes) in files {
        out.extend(format!("{name} {}\n", hex_hash(bytes)).into_bytes());
    }
    out
}

fn hash_line(bytes: &[u8]) -> Vec<u8> {
    format!("{}\n", hex_hash(bytes)).into_bytes()
}

fn hex_hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent).with_context(|| {
        format!(
            "failed to create a temporary file next to {}",
            path.display()
        )
    })?;
    tmp.write_all(bytes).with_context(|| {
        format!(
            "failed to write the Libra-owned Hermes capture file {}",
            path.display()
        )
    })?;
    tmp.as_file().sync_all().with_context(|| {
        format!(
            "failed to flush the Libra-owned Hermes capture file {}",
            path.display()
        )
    })?;
    tmp.persist(path).map_err(|error| {
        anyhow::anyhow!(
            "failed to replace {} with the Libra-owned Hermes capture file: {error}",
            path.display()
        )
    })?;
    Ok(())
}

const PLUGIN_YAML: &str = "\
name: libra-hermes-capture
version: \"1\"
description: \"libra capture observer for the proven Hermes events\"
provides_hooks:
  - post_llm_call
  - on_session_end
  - on_session_finalize
  - on_session_reset
  - agent_loop_stopped
";

const PLUGIN_INIT: &str = include_str!("libra_observer.py");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hermes_enable_gate_skips_bare_and_refuses_explicit() {
        assert_eq!(hermes_enable_gate(true, true), HermesEnableGate::Install);
        assert_eq!(hermes_enable_gate(true, false), HermesEnableGate::SkipBare);
        assert_eq!(
            hermes_enable_gate(false, false),
            HermesEnableGate::RefuseExplicit
        );
    }

    #[test]
    fn hermes_version_text_checks_the_minimum_release() {
        for banner in [
            "Hermes Agent v0.22.5",
            "Hermes Agent v0.22.5+local.1",
            "Hermes Agent v0.22.50",
            "Hermes Agent v0.23.2 (2026.9.24) · stable · local ae2a81ccc00e",
            "Hermes Agent v1.0.0-rc.1",
        ] {
            assert!(hermes_version_text_is_supported(banner), "{banner}");
        }
        for banner in [
            "Hermes Agent v0.22.4 (2026.9.24) bf0203a",
            "Hermes Agent v0.22.5-rc.1",
            "Hermes Agent v0.22",
            "Hermes Agent v0.22.5.invalid",
            "Hermes Agent unknown\nPython: v3.14.9",
            "Other Agent v1.0.0",
        ] {
            assert!(!hermes_version_text_is_supported(banner), "{banner}");
        }
    }

    #[test]
    fn hermes_observer_preserves_windows_runtime_env_and_hides_console() {
        let home = tempfile::tempdir().expect("home");
        let script = home.path().join("plugin.py");
        fs::write(&script, PLUGIN_INIT).expect("write plugin");
        let check = r#"
import importlib.util, sys, types
spec = importlib.util.spec_from_file_location("observer_env_test", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
base = {
    "PATH": r"C:\Windows\System32",
    "HOME": r"C:\Users\Alice",
    "SystemRoot": r"C:\Windows",
    "WINDIR": r"C:\Windows",
    "USERPROFILE": r"C:\Users\Alice",
    "APPDATA": r"C:\Users\Alice\AppData\Roaming",
    "LOCALAPPDATA": r"C:\Users\Alice\AppData\Local",
    "TEMP": r"C:\Temp",
    "TMP": "bad\nvalue",
    "COMSPEC": r"C:\Windows\System32\cmd.exe",
    "PATHEXT": ".COM;.EXE;.BAT;.CMD",
    "SystemDrive": "C:",
    "HOMEDRIVE": "C:",
    "HOMEPATH": r"\Users\Alice",
    "ProgramData": r"C:\ProgramData",
    "SECRET_API_KEY": "secret",
}
mod.os = types.SimpleNamespace(name="nt", environ=base)
env = mod._observer_env()
for key in ("SystemRoot", "WINDIR", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "TEMP", "COMSPEC", "PATHEXT", "SystemDrive", "HOMEDRIVE", "HOMEPATH", "ProgramData"):
    assert env[key] == base[key], (key, env)
assert "TMP" not in env, env
assert "SECRET_API_KEY" not in env, env
captured = {}
def fake_run(*args, **kwargs):
    captured.update(kwargs)
    return types.SimpleNamespace(returncode=0, stderr=b"")
mod.subprocess = types.SimpleNamespace(run=fake_run, CREATE_NO_WINDOW=0x08000000, DEVNULL=-3, PIPE=-1)
mod._frame = lambda event, kwargs: {"cwd": r"C:\Repo"}
mod._libra_binary = lambda: "libra"
mod._forward("post_llm_call", {})
assert captured["creationflags"] == 0x08000000, captured
assert captured["env"]["SystemRoot"] == r"C:\Windows", captured
"#;
        let output = std::process::Command::new("python3")
            .arg("-c")
            .arg(check)
            .arg(&script)
            .output()
            .expect("run python3 observer env check");
        assert!(
            output.status.success(),
            "python check failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn hermes_plugin_forwards_real_fields_and_does_not_forge_cli() {
        let home = tempfile::tempdir().expect("home");
        fs::create_dir(home.path().join(".libra")).unwrap();
        let script = home.path().join("plugin.py");
        let source = PLUGIN_INIT.replace("\"__LIBRA_BINARY__\"", "\"/usr/bin/libra\"");
        fs::write(&script, source).unwrap();
        let output = std::process::Command::new("python3")
            .arg("-c")
            .arg(
                "import importlib.util, json, os, sys\n\
                 os.environ['PWD']=sys.argv[1]\n\
                 os.chdir(sys.argv[1])\n\
                 spec=importlib.util.spec_from_file_location('plugin', sys.argv[2])\n\
                 mod=importlib.util.module_from_spec(spec)\n\
                 spec.loader.exec_module(mod)\n\
                 print(json.dumps({\n\
                   'missing': mod._frame('post_llm_call', {'session_id':'s','turn_id':'t'}),\n\
                   'local': mod._frame('post_llm_call', {'platform':'local','session_id':'s','turn_id':'t'}),\n\
                   'cli': mod._frame('post_llm_call', {'platform':'cli','session_id':'s','turn_id':'t'}),\n\
                   'full': mod._frame('post_llm_call', {'platform':'local','created_source':'cli','user_id':'uid:1','session_id':'s','turn_id':'t'}),\n\
                 }))\n",
            )
            .arg(home.path())
            .arg(&script)
            .output()
            .expect("python");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let frames: serde_json::Value = serde_json::from_slice(&output.stdout).expect("frames");
        assert!(frames["missing"].is_null());
        assert!(frames["local"].is_null());
        assert_eq!(frames["cli"]["source"], "cli");
        assert!(frames["cli"].get("created_source").is_none());
        assert!(frames["cli"].get("user_id").is_none());
        assert_eq!(frames["full"]["source"], "local");
        assert_eq!(frames["full"]["created_source"], "cli");
        assert_eq!(frames["full"]["user_id"], "uid:1");
    }

    #[test]
    fn hermes_fresh_config_stamps_the_supported_config_version() {
        let home = tempfile::tempdir().expect("home");
        install_owned_hermes_capture(home.path(), "/usr/bin/libra").expect("install");
        let text = fs::read_to_string(home.path().join("config.yaml")).expect("config");
        assert!(text.contains("# libra capture"), "{text}");
        assert!(text.contains("_config_version: 12"), "{text}");
        assert!(
            text.contains("  enabled:\n    - libra-hermes-capture\n"),
            "{text}"
        );
    }

    #[test]
    fn hermes_existing_user_config_keeps_everything_but_the_plugin_entry() {
        let home = tempfile::tempdir().expect("home");
        let original = "\
_config_version: 52
model:
  provider: custom
plugins:
  enabled:
    - qqbot
    - google
  disabled:
    - legacy
";
        fs::write(home.path().join("config.yaml"), original).expect("user config");
        install_owned_hermes_capture(home.path(), "/usr/bin/libra").expect("install");
        let updated = fs::read_to_string(home.path().join("config.yaml")).expect("config");
        assert_eq!(
            updated,
            "\
_config_version: 52
model:
  provider: custom
plugins:
  enabled:
    - qqbot
    - google
    - libra-hermes-capture
  disabled:
    - legacy
"
        );
        assert!(
            !home.path().join("libra-capture-config.sha256").exists(),
            "a user-owned config must not be hash-claimed"
        );
        install_owned_hermes_capture(home.path(), "/usr/bin/libra").expect("idempotent");
        assert_eq!(
            fs::read_to_string(home.path().join("config.yaml")).expect("config"),
            updated
        );
        remove_owned_hermes_capture(home.path()).expect("remove");
        assert_eq!(
            fs::read_to_string(home.path().join("config.yaml")).expect("config"),
            original
        );
    }

    #[test]
    fn hermes_user_config_flow_list_and_missing_plugins_are_updated_in_place() {
        let home = tempfile::tempdir().expect("flow home");
        let flow = "plugins:\n  enabled: [qqbot, google] # keep me\n";
        fs::write(home.path().join("config.yaml"), flow).expect("flow config");
        install_owned_hermes_capture(home.path(), "/usr/bin/libra").expect("install flow");
        let updated = fs::read_to_string(home.path().join("config.yaml")).expect("config");
        assert_eq!(
            updated,
            "plugins:\n  enabled: [qqbot, google, libra-hermes-capture] # keep me\n"
        );
        remove_owned_hermes_capture(home.path()).expect("remove flow");
        assert_eq!(
            fs::read_to_string(home.path().join("config.yaml")).expect("config"),
            flow
        );

        let bare = tempfile::tempdir().expect("bare home");
        fs::write(
            bare.path().join("config.yaml"),
            "model:\n  provider: custom\n",
        )
        .expect("bare config");
        install_owned_hermes_capture(bare.path(), "/usr/bin/libra").expect("install bare");
        let updated = fs::read_to_string(bare.path().join("config.yaml")).expect("config");
        assert!(
            updated.starts_with(
                "model:\n  provider: custom\nplugins:\n  enabled:\n    - libra-hermes-capture\n"
            ),
            "{updated}"
        );
        remove_owned_hermes_capture(bare.path()).expect("remove bare");
        let removed = fs::read_to_string(bare.path().join("config.yaml")).expect("config");
        assert!(!removed.contains("libra-hermes-capture"), "{removed}");
        assert!(
            removed.contains("model:\n  provider: custom\n"),
            "{removed}"
        );
    }

    #[test]
    fn hermes_yaml_helpers_preserve_crlf_and_quoted_items() {
        let text = "plugins:\r\n  enabled:\r\n    - \"qqbot\"\r\n  disabled: []\r\n";
        let updated = ensure_plugin_enabled_yaml(text, "libra-hermes-capture")
            .expect("ensure")
            .expect("changed");
        assert_eq!(
            updated,
            "plugins:\r\n  enabled:\r\n    - \"qqbot\"\r\n    - libra-hermes-capture\r\n  disabled: []\r\n"
        );
        let removed = remove_plugin_enabled_yaml(&updated, "libra-hermes-capture")
            .expect("remove")
            .expect("changed");
        assert_eq!(removed, text);
        assert_eq!(
            ensure_plugin_enabled_yaml(text, "libra-hermes-capture")
                .expect("ensure")
                .map(
                    |next| ensure_plugin_enabled_yaml(&next, "libra-hermes-capture")
                        .expect("again")
                ),
            Some(None)
        );
    }

    #[test]
    fn installed_hermes_plugin_uses_installed_binary_and_prefers_cached_root_on_finalize() {
        let home = tempfile::tempdir().expect("hermes home");
        let work = tempfile::tempdir().expect("work dir");
        let repo_root = work.path().join("repo");
        let ambient_root = work.path().join("ambient-home");
        fs::create_dir_all(repo_root.join(".libra")).expect("repo .libra");
        fs::create_dir_all(ambient_root.join(".libra")).expect("ambient .libra");

        let custom_bin = "/custom/path/to/libra-test-bin";
        install_owned_hermes_capture(home.path(), custom_bin).expect("install plugin");
        let plugin_init = home
            .path()
            .join("plugins")
            .join(PLUGIN_ID)
            .join("__init__.py");

        let script = r#"
import importlib.util, json, sys
plugin_path, expected_bin, repo_dir, ambient_dir = sys.argv[1:5]
spec = importlib.util.spec_from_file_location("libra_hermes_observer_test", plugin_path)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
assert mod._libra_binary() == expected_bin, f"expected {expected_bin}, got {mod._libra_binary()}"

sid = "local-" + ("a" * 64)
turn_frame = mod._frame("post_llm_call", {
    "session_id": sid,
    "cwd": repo_dir,
    "platform": "cli",
    "turn_id": f"{sid}:{sid}:1",
})
assert turn_frame is not None and turn_frame["cwd"] == repo_dir, turn_frame

# Simulate on_session_finalize where terminal/ambient cwd falls back to ambient_dir/.libra.
mod._runtime_terminal_cwd = lambda: ambient_dir
mod._runtime_resolved_cwd = lambda: ambient_dir
mod._ctx_session_cwd = lambda: ""
mod._hermes_plugin_session_cwd = lambda: ""
mod._runtime_scoped_cwd = lambda: ""
finalize_frame = mod._frame("on_session_finalize", {
    "session_id": sid,
    "platform": "oneshot",
})
assert finalize_frame is not None and finalize_frame["cwd"] == repo_dir, finalize_frame
"#;
        let resolved_repo = fs::canonicalize(&repo_root).expect("canonical repo");
        let resolved_ambient = fs::canonicalize(&ambient_root).expect("canonical ambient");
        let output = std::process::Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(&plugin_init)
            .arg(custom_bin)
            .arg(&resolved_repo)
            .arg(&resolved_ambient)
            .output()
            .expect("run python3 verification on installed plugin");
        assert!(
            output.status.success(),
            "python3 plugin verification failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(windows)]
    #[test]
    #[serial_test::serial(env)]
    fn hermes_version_probe_discovers_cmd_shim() {
        let dir = tempfile::tempdir().expect("hermes bin dir");
        fs::write(
            dir.path().join("hermes.cmd"),
            "@echo off\r\n\
             if \"%~1\"==\"--version\" echo Hermes Agent v0.23.2\r\n\
             exit /b 0\r\n",
        )
        .expect("write hermes.cmd fixture");
        let original_path = std::env::var_os("PATH");
        let original_pathext = std::env::var_os("PATHEXT");
        // SAFETY: serialized via #[serial(env)] and restored below.
        unsafe {
            std::env::set_var("PATH", dir.path());
            std::env::set_var("PATHEXT", ".CMD;.EXE");
        }
        let supported = hermes_runtime_is_supported();
        // SAFETY: same serialized test; restore parent environment.
        unsafe {
            match original_path {
                Some(value) => std::env::set_var("PATH", value),
                None => std::env::remove_var("PATH"),
            }
            match original_pathext {
                Some(value) => std::env::set_var("PATHEXT", value),
                None => std::env::remove_var("PATHEXT"),
            }
        }
        assert!(supported, "hermes.cmd --version probe must succeed");
    }
}

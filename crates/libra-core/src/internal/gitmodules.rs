//! `.gitmodules` INI parser, serializer, and safe submodule metadata validation (GAW-04 / #552).

use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub const GITMODULES_FILE: &str = ".gitmodules";

#[derive(Debug, thiserror::Error)]
pub enum GitmodulesError {
    #[error("failed to read or write '{path}': {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("invalid .gitmodules syntax at line {line}: {message}")]
    Syntax { line: usize, message: String },
    #[error("invalid submodule name '{name}': {reason}")]
    InvalidName { name: String, reason: &'static str },
    #[error("invalid submodule path '{path}': {reason}")]
    InvalidPath { path: String, reason: &'static str },
    #[error("invalid submodule url '{url}': {reason}")]
    InvalidUrl { url: String, reason: &'static str },
    #[error("submodule '{name}' is missing required '{field}' key")]
    MissingField { name: String, field: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmoduleEntry {
    pub name: String,
    pub path: String,
    pub url: String,
    pub branch: Option<String>,
    pub shallow: Option<bool>,
    pub update: Option<String>,
    pub ignore: Option<String>,
    pub fetch_recurse_submodules: Option<String>,
    pub extra: Vec<(String, String)>,
}

impl SubmoduleEntry {
    pub fn new(name: impl Into<String>, path: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            path: normalize_submodule_path(&path.into()),
            url: url.into(),
            branch: None,
            shallow: None,
            update: None,
            ignore: None,
            fetch_recurse_submodules: None,
            extra: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<(), GitmodulesError> {
        validate_submodule_name(&self.name)?;
        validate_submodule_path(&self.path)?;
        validate_submodule_url(&self.url)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Gitmodules {
    entries: Vec<SubmoduleEntry>,
}

impl Gitmodules {
    pub fn entries(&self) -> &[SubmoduleEntry] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn find_by_path(&self, path: &str) -> Option<&SubmoduleEntry> {
        let normalized = normalize_submodule_path(path);
        self.entries.iter().find(|entry| entry.path == normalized)
    }

    pub fn find_by_path_mut(&mut self, path: &str) -> Option<&mut SubmoduleEntry> {
        let normalized = normalize_submodule_path(path);
        self.entries
            .iter_mut()
            .find(|entry| entry.path == normalized)
    }

    pub fn find_by_name(&self, name: &str) -> Option<&SubmoduleEntry> {
        self.entries.iter().find(|entry| entry.name == name)
    }

    pub fn find_by_name_mut(&mut self, name: &str) -> Option<&mut SubmoduleEntry> {
        self.entries.iter_mut().find(|entry| entry.name == name)
    }

    pub fn upsert(&mut self, mut entry: SubmoduleEntry) -> Result<(), GitmodulesError> {
        entry.path = normalize_submodule_path(&entry.path);
        entry.validate()?;
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|item| item.name == entry.name || item.path == entry.path)
        {
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
        Ok(())
    }

    pub fn remove_by_name(&mut self, name: &str) -> Option<SubmoduleEntry> {
        let pos = self.entries.iter().position(|entry| entry.name == name)?;
        Some(self.entries.remove(pos))
    }

    pub fn load_from_worktree(workdir: &Path) -> Result<Self, GitmodulesError> {
        #[cfg(unix)]
        {
            load_from_worktree_unix(workdir)
        }
        #[cfg(not(unix))]
        {
            let path = workdir.join(GITMODULES_FILE);
            match fs::symlink_metadata(&path) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(GitmodulesError::InvalidPath {
                            path: GITMODULES_FILE.to_string(),
                            reason: ".gitmodules must not be a symlink",
                        });
                    }
                    if !meta.is_file() {
                        return Err(GitmodulesError::InvalidPath {
                            path: GITMODULES_FILE.to_string(),
                            reason: ".gitmodules is not a regular file",
                        });
                    }
                    Self::parse_file(&path)
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
                Err(source) => Err(GitmodulesError::Io { path, source }),
            }
        }
    }

    pub fn parse_file(path: &Path) -> Result<Self, GitmodulesError> {
        let content = fs::read_to_string(path).map_err(|source| GitmodulesError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&content)
    }

    pub fn parse(content: &str) -> Result<Self, GitmodulesError> {
        #[derive(Default)]
        struct RawSection {
            name: String,
            path: Option<String>,
            url: Option<String>,
            branch: Option<String>,
            shallow: Option<bool>,
            update: Option<String>,
            ignore: Option<String>,
            fetch_recurse_submodules: Option<String>,
            extra: Vec<(String, String)>,
        }

        let mut sections: Vec<RawSection> = Vec::new();
        let mut current: Option<usize> = None;

        for (idx, raw_line) in content.lines().enumerate() {
            let line_no = idx + 1;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if trimmed.starts_with('[') {
                let header = parse_section_header(trimmed, line_no)?;
                if header.section.eq_ignore_ascii_case("submodule") {
                    let Some(sub_name) = header.subsection else {
                        return Err(GitmodulesError::Syntax {
                            line: line_no,
                            message: "submodule section requires a quoted name".to_string(),
                        });
                    };
                    validate_submodule_name(&sub_name)?;
                    if let Some(pos) = sections.iter().position(|s| s.name == sub_name) {
                        current = Some(pos);
                    } else {
                        sections.push(RawSection {
                            name: sub_name,
                            ..RawSection::default()
                        });
                        current = Some(sections.len() - 1);
                    }
                } else {
                    // Ignore non-submodule sections gracefully.
                    current = None;
                }
                continue;
            }

            let Some(section_idx) = current else {
                continue;
            };
            let (key, value) = parse_key_value(trimmed, line_no)?;
            let sec = &mut sections[section_idx];
            match key.to_ascii_lowercase().as_str() {
                "path" => sec.path = Some(normalize_submodule_path(&value)),
                "url" => sec.url = Some(value),
                "branch" => sec.branch = Some(value),
                "shallow" => {
                    let parsed =
                        parse_git_bool_value(&value).ok_or_else(|| GitmodulesError::Syntax {
                            line: line_no,
                            message: format!("invalid boolean value '{value}' for 'shallow'"),
                        })?;
                    sec.shallow = Some(parsed);
                }
                "update" => sec.update = Some(value),
                "ignore" => sec.ignore = Some(value),
                "fetchrecursesubmodules" => sec.fetch_recurse_submodules = Some(value),
                _ => sec.extra.push((key, value)),
            }
        }

        let mut entries = Vec::with_capacity(sections.len());
        for sec in sections {
            let path = sec.path.ok_or_else(|| GitmodulesError::MissingField {
                name: sec.name.clone(),
                field: "path",
            })?;
            let url = sec.url.ok_or_else(|| GitmodulesError::MissingField {
                name: sec.name.clone(),
                field: "url",
            })?;
            let entry = SubmoduleEntry {
                name: sec.name,
                path,
                url,
                branch: sec.branch,
                shallow: sec.shallow,
                update: sec.update,
                ignore: sec.ignore,
                fetch_recurse_submodules: sec.fetch_recurse_submodules,
                extra: sec.extra,
            };
            entry.validate()?;
            entries.push(entry);
        }

        Ok(Self { entries })
    }

    pub fn to_ini_string(&self) -> String {
        let mut out = String::new();
        for entry in &self.entries {
            out.push_str("[submodule \"");
            out.push_str(&escape_ini_subsection(&entry.name));
            out.push_str("\"]\n");
            out.push_str("\tpath = ");
            out.push_str(&format_ini_value(&entry.path));
            out.push('\n');
            out.push_str("\turl = ");
            out.push_str(&format_ini_value(&entry.url));
            out.push('\n');
            if let Some(branch) = &entry.branch {
                out.push_str("\tbranch = ");
                out.push_str(&format_ini_value(branch));
                out.push('\n');
            }
            if let Some(shallow) = entry.shallow {
                out.push_str("\tshallow = ");
                out.push_str(if shallow { "true" } else { "false" });
                out.push('\n');
            }
            if let Some(update) = &entry.update {
                out.push_str("\tupdate = ");
                out.push_str(&format_ini_value(update));
                out.push('\n');
            }
            if let Some(ignore) = &entry.ignore {
                out.push_str("\tignore = ");
                out.push_str(&format_ini_value(ignore));
                out.push('\n');
            }
            if let Some(fetch_recurse) = &entry.fetch_recurse_submodules {
                out.push_str("\tfetchRecurseSubmodules = ");
                out.push_str(&format_ini_value(fetch_recurse));
                out.push('\n');
            }
            for (k, v) in &entry.extra {
                out.push('\t');
                out.push_str(k);
                out.push_str(" = ");
                out.push_str(&format_ini_value(v));
                out.push('\n');
            }
        }
        out
    }

    pub fn write_to_worktree(&self, workdir: &Path) -> Result<(), GitmodulesError> {
        let content = self.to_ini_string();
        #[cfg(unix)]
        {
            write_to_worktree_unix(workdir, content.as_bytes())
        }
        #[cfg(not(unix))]
        {
            write_to_worktree_fallback(workdir, content.as_bytes())
        }
    }
}

#[cfg(unix)]
fn open_worktree_dir_fd_unix(workdir: &Path) -> Result<fs::File, GitmodulesError> {
    use std::os::unix::fs::OpenOptionsExt;

    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(workdir)
        .map_err(|source| {
            if source.raw_os_error() == Some(libc::ELOOP) {
                GitmodulesError::InvalidPath {
                    path: workdir.display().to_string(),
                    reason: "worktree root must not be a symlink",
                }
            } else {
                GitmodulesError::Io {
                    path: workdir.to_path_buf(),
                    source,
                }
            }
        })
}

#[cfg(unix)]
fn verify_gitmodules_leaf_unix(dir_fd: &fs::File, workdir: &Path) -> Result<(), GitmodulesError> {
    use std::os::fd::AsRawFd;

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is an open directory fd, `c".gitmodules"` is a valid NUL-terminated
    // single-component filename, and `st` is valid writable storage for `libc::stat`.
    let rc = unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            c".gitmodules".as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        let file_type = st.st_mode & libc::S_IFMT;
        if file_type == libc::S_IFLNK {
            return Err(GitmodulesError::InvalidPath {
                path: GITMODULES_FILE.to_string(),
                reason: ".gitmodules must not be a symlink",
            });
        }
        if file_type != libc::S_IFREG {
            return Err(GitmodulesError::InvalidPath {
                path: GITMODULES_FILE.to_string(),
                reason: ".gitmodules is not a regular file",
            });
        }
        Ok(())
    } else {
        let source = io::Error::last_os_error();
        if source.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(GitmodulesError::Io {
                path: workdir.join(GITMODULES_FILE),
                source,
            })
        }
    }
}

#[cfg(unix)]
fn load_from_worktree_unix(workdir: &Path) -> Result<Gitmodules, GitmodulesError> {
    use std::{
        io::Read,
        os::fd::{AsRawFd, FromRawFd},
    };

    let dir_fd = open_worktree_dir_fd_unix(workdir)?;
    verify_gitmodules_leaf_unix(&dir_fd, workdir)?;
    // SAFETY: `dir_fd` is a valid directory fd and `c".gitmodules"` is a NUL-terminated
    // single path component opened with `O_NOFOLLOW | O_CLOEXEC`.
    let raw_fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c".gitmodules".as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        let source = io::Error::last_os_error();
        if source.kind() == io::ErrorKind::NotFound {
            return Ok(Gitmodules::default());
        }
        if source.raw_os_error() == Some(libc::ELOOP) {
            return Err(GitmodulesError::InvalidPath {
                path: GITMODULES_FILE.to_string(),
                reason: ".gitmodules must not be a symlink",
            });
        }
        return Err(GitmodulesError::Io {
            path: workdir.join(GITMODULES_FILE),
            source,
        });
    }
    // SAFETY: `raw_fd` is a freshly opened, uniquely owned file descriptor.
    let mut file = unsafe { fs::File::from_raw_fd(raw_fd) };
    let meta = file.metadata().map_err(|source| GitmodulesError::Io {
        path: workdir.join(GITMODULES_FILE),
        source,
    })?;
    if !meta.is_file() {
        return Err(GitmodulesError::InvalidPath {
            path: GITMODULES_FILE.to_string(),
            reason: ".gitmodules is not a regular file",
        });
    }
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|source| GitmodulesError::Io {
            path: workdir.join(GITMODULES_FILE),
            source,
        })?;
    Gitmodules::parse(&content)
}

#[cfg(unix)]
struct UnixTempEntryGuard {
    dir_fd: libc::c_int,
    name: std::ffi::CString,
    armed: bool,
}

#[cfg(unix)]
impl Drop for UnixTempEntryGuard {
    fn drop(&mut self) {
        if self.armed {
            // SAFETY: `self.dir_fd` outlives this guard in `write_to_worktree_unix`,
            // and `self.name` is a valid NUL-terminated single-component filename.
            unsafe {
                libc::unlinkat(self.dir_fd, self.name.as_ptr(), 0);
            }
        }
    }
}

#[cfg(unix)]
fn write_to_worktree_unix(workdir: &Path, content: &[u8]) -> Result<(), GitmodulesError> {
    use std::{
        ffi::CString,
        io::Write,
        os::fd::{AsRawFd, FromRawFd},
        sync::atomic::{AtomicU64, Ordering},
    };

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let target_display = workdir.join(GITMODULES_FILE);
    let dir_fd = open_worktree_dir_fd_unix(workdir)?;
    verify_gitmodules_leaf_unix(&dir_fd, workdir)?;

    let pid = std::process::id();
    let mut staged: Option<(fs::File, CString)> = None;
    for _ in 0..64 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".gitmodules.tmp.{pid}.{seq}");
        let c_tmp = CString::new(tmp_name).map_err(|_| GitmodulesError::InvalidPath {
            path: GITMODULES_FILE.to_string(),
            reason: "temporary filename contains NUL",
        })?;
        // SAFETY: `dir_fd` is a pinned directory fd opened with `O_NOFOLLOW`,
        // `c_tmp` is a single-component NUL-terminated filename, and
        // `O_CREAT | O_EXCL | O_NOFOLLOW` creates a new regular file strictly inside `dir_fd`.
        let raw_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                c_tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o666 as libc::c_uint,
            )
        };
        if raw_fd >= 0 {
            // SAFETY: `raw_fd` is a newly created, uniquely owned descriptor.
            let file = unsafe { fs::File::from_raw_fd(raw_fd) };
            staged = Some((file, c_tmp));
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(GitmodulesError::Io {
                path: target_display,
                source: err,
            });
        }
    }
    let (mut tmp_file, c_tmp) = staged.ok_or_else(|| GitmodulesError::Io {
        path: target_display.clone(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted temporary filename attempts for .gitmodules",
        ),
    })?;
    let mut guard = UnixTempEntryGuard {
        dir_fd: dir_fd.as_raw_fd(),
        name: c_tmp,
        armed: true,
    };

    tmp_file
        .write_all(content)
        .map_err(|source| GitmodulesError::Io {
            path: target_display.clone(),
            source,
        })?;
    tmp_file.sync_all().map_err(|source| GitmodulesError::Io {
        path: target_display.clone(),
        source,
    })?;
    drop(tmp_file);

    // Re-verify target right before publication so an existing symlink or directory
    // is rejected fail-closed.
    verify_gitmodules_leaf_unix(&dir_fd, workdir)?;

    // SAFETY: `guard.name` and `c".gitmodules"` are single-component filenames inside
    // the same pinned `dir_fd`. `renameat` atomically replaces the directory entry
    // without following a destination symlink.
    let rc = unsafe {
        libc::renameat(
            dir_fd.as_raw_fd(),
            guard.name.as_ptr(),
            dir_fd.as_raw_fd(),
            c".gitmodules".as_ptr(),
        )
    };
    if rc != 0 {
        return Err(GitmodulesError::Io {
            path: target_display,
            source: io::Error::last_os_error(),
        });
    }
    guard.armed = false;

    if let Err(source) = dir_fd.sync_all()
        && source.raw_os_error() != Some(libc::EINVAL)
    {
        return Err(GitmodulesError::Io {
            path: workdir.to_path_buf(),
            source,
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn verify_gitmodules_leaf_fallback(path: &Path) -> Result<(), GitmodulesError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(GitmodulesError::InvalidPath {
                    path: GITMODULES_FILE.to_string(),
                    reason: ".gitmodules must not be a symlink",
                });
            }
            if !meta.is_file() {
                return Err(GitmodulesError::InvalidPath {
                    path: GITMODULES_FILE.to_string(),
                    reason: ".gitmodules is not a regular file",
                });
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(GitmodulesError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

#[cfg(not(unix))]
struct FallbackTempFileGuard {
    path: PathBuf,
    armed: bool,
}

#[cfg(not(unix))]
impl Drop for FallbackTempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(not(unix))]
fn write_to_worktree_fallback(workdir: &Path, content: &[u8]) -> Result<(), GitmodulesError> {
    use std::{
        io::Write,
        sync::atomic::{AtomicU64, Ordering},
    };

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let path = workdir.join(GITMODULES_FILE);
    verify_gitmodules_leaf_fallback(&path)?;

    let pid = std::process::id();
    let mut staged: Option<(fs::File, PathBuf)> = None;
    for _ in 0..64 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = workdir.join(format!(".gitmodules.tmp.{pid}.{seq}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => {
                staged = Some((file, tmp_path));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(GitmodulesError::Io { path, source }),
        }
    }
    let (mut tmp_file, tmp_path) = staged.ok_or_else(|| GitmodulesError::Io {
        path: path.clone(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted temporary filename attempts for .gitmodules",
        ),
    })?;
    let mut guard = FallbackTempFileGuard {
        path: tmp_path.clone(),
        armed: true,
    };

    tmp_file
        .write_all(content)
        .map_err(|source| GitmodulesError::Io {
            path: path.clone(),
            source,
        })?;
    tmp_file.sync_all().map_err(|source| GitmodulesError::Io {
        path: path.clone(),
        source,
    })?;
    drop(tmp_file);

    verify_gitmodules_leaf_fallback(&path)?;
    fs::rename(&tmp_path, &path).map_err(|source| GitmodulesError::Io { path, source })?;
    guard.armed = false;
    Ok(())
}

struct SectionHeader {
    section: String,
    subsection: Option<String>,
}

fn parse_section_header(line: &str, line_no: usize) -> Result<SectionHeader, GitmodulesError> {
    let rest = line
        .strip_prefix('[')
        .ok_or_else(|| GitmodulesError::Syntax {
            line: line_no,
            message: "expected '['".to_string(),
        })?;
    let mut chars = rest.chars().peekable();
    let mut section = String::new();
    while let Some(&ch) = chars.peek() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '.' {
            section.push(ch);
            chars.next();
        } else {
            break;
        }
    }
    if section.is_empty() {
        return Err(GitmodulesError::Syntax {
            line: line_no,
            message: "empty section name".to_string(),
        });
    }
    while let Some(&ch) = chars.peek() {
        if ch == ' ' || ch == '\t' {
            chars.next();
        } else {
            break;
        }
    }
    let subsection = if chars.peek() == Some(&'"') {
        chars.next();
        let mut sub = String::new();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    let Some(escaped) = chars.next() else {
                        return Err(GitmodulesError::Syntax {
                            line: line_no,
                            message: "unterminated escape in section header".to_string(),
                        });
                    };
                    sub.push(escaped);
                }
                '"' => {
                    closed = true;
                    break;
                }
                _ => sub.push(ch),
            }
        }
        if !closed {
            return Err(GitmodulesError::Syntax {
                line: line_no,
                message: "unterminated quoted subsection name".to_string(),
            });
        }
        Some(sub)
    } else {
        None
    };

    while let Some(&ch) = chars.peek() {
        if ch == ' ' || ch == '\t' {
            chars.next();
        } else {
            break;
        }
    }
    if chars.next() != Some(']') {
        return Err(GitmodulesError::Syntax {
            line: line_no,
            message: "expected closing ']' in section header".to_string(),
        });
    }
    let trailing: String = chars.collect();
    let trailing = trailing.trim();
    if !trailing.is_empty() && !trailing.starts_with('#') && !trailing.starts_with(';') {
        return Err(GitmodulesError::Syntax {
            line: line_no,
            message: format!("unexpected trailing tokens after ']': {trailing}"),
        });
    }
    Ok(SectionHeader {
        section,
        subsection,
    })
}

fn parse_key_value(line: &str, line_no: usize) -> Result<(String, String), GitmodulesError> {
    let Some((raw_key, raw_val)) = line.split_once('=') else {
        // Git treats key-only lines in config files as boolean `true`.
        let key = line.trim();
        if key.is_empty() {
            return Err(GitmodulesError::Syntax {
                line: line_no,
                message: "empty configuration key".to_string(),
            });
        }
        return Ok((key.to_string(), "true".to_string()));
    };
    let key = raw_key.trim();
    if key.is_empty() {
        return Err(GitmodulesError::Syntax {
            line: line_no,
            message: "empty configuration key".to_string(),
        });
    }
    let value = unescape_ini_value(raw_val.trim(), line_no)?;
    Ok((key.to_string(), value))
}

fn unescape_ini_value(raw: &str, line_no: usize) -> Result<String, GitmodulesError> {
    let mut out = String::new();
    let mut in_quotes = false;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '\\' => {
                let Some(next) = chars.next() else {
                    return Err(GitmodulesError::Syntax {
                        line: line_no,
                        message: "trailing backslash in value".to_string(),
                    });
                };
                match next {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'b' => out.push('\u{0008}'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => out.push(other),
                }
            }
            '#' | ';' if !in_quotes => break,
            _ => out.push(ch),
        }
    }
    if in_quotes {
        return Err(GitmodulesError::Syntax {
            line: line_no,
            message: "unterminated quote in value".to_string(),
        });
    }
    Ok(out.trim_end().to_string())
}

fn escape_ini_subsection(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out
}

fn format_ini_value(value: &str) -> String {
    let needs_quotes = value.starts_with(' ')
        || value.ends_with(' ')
        || value.contains('#')
        || value.contains(';')
        || value.contains('"')
        || value.contains('\\')
        || value.contains('\t');
    if !needs_quotes {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn parse_git_bool_value(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" | "" => Some(false),
        _ => None,
    }
}

pub fn normalize_submodule_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let stripped = replaced.trim_end_matches('/');
    let stripped = stripped.strip_prefix("./").unwrap_or(stripped);
    stripped.to_string()
}

/// Validate a submodule logical name (CVE-2018-11235 / Git `check_submodule_name`).
pub fn validate_submodule_name(name: &str) -> Result<(), GitmodulesError> {
    if name.is_empty() {
        return Err(GitmodulesError::InvalidName {
            name: name.to_string(),
            reason: "submodule name must not be empty",
        });
    }
    if name.contains('\0') || name.contains('\n') || name.contains('\r') {
        return Err(GitmodulesError::InvalidName {
            name: name.to_string(),
            reason: "submodule name must not contain control characters",
        });
    }
    if name.starts_with('-') {
        return Err(GitmodulesError::InvalidName {
            name: name.to_string(),
            reason: "submodule name must not start with '-'",
        });
    }
    let normalized = name.replace('\\', "/");
    if normalized.starts_with('/') || normalized.ends_with('/') {
        return Err(GitmodulesError::InvalidName {
            name: name.to_string(),
            reason: "submodule name must not start or end with a path separator",
        });
    }
    for component in normalized.split('/') {
        if component.is_empty()
            || component == "."
            || component == ".."
            || component.eq_ignore_ascii_case(".git")
            || component.eq_ignore_ascii_case(".libra")
        {
            return Err(GitmodulesError::InvalidName {
                name: name.to_string(),
                reason: "submodule name contains forbidden path segment",
            });
        }
    }
    Ok(())
}

/// Validate a submodule relative path: rejects empty paths, absolute paths,
/// Windows drive prefixes, `.` / `..` segments, and `.git`/`.libra` components.
pub fn validate_submodule_path(path: &str) -> Result<(), GitmodulesError> {
    if path.is_empty() {
        return Err(GitmodulesError::InvalidPath {
            path: path.to_string(),
            reason: "submodule path must not be empty",
        });
    }
    if path.contains('\0') || path.contains('\n') || path.contains('\r') {
        return Err(GitmodulesError::InvalidPath {
            path: path.to_string(),
            reason: "submodule path must not contain control characters",
        });
    }
    let normalized = path.replace('\\', "/");
    let bytes = normalized.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if normalized.starts_with('/') || has_drive {
        return Err(GitmodulesError::InvalidPath {
            path: path.to_string(),
            reason: "submodule path must be relative to the repository root",
        });
    }
    if normalized.ends_with('/') {
        return Err(GitmodulesError::InvalidPath {
            path: path.to_string(),
            reason: "submodule path must not end with '/'",
        });
    }
    for component in normalized.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(GitmodulesError::InvalidPath {
                path: path.to_string(),
                reason: "submodule path must not contain '.', '..', or empty segments",
            });
        }
        if component.eq_ignore_ascii_case(".git") || component.eq_ignore_ascii_case(".libra") {
            return Err(GitmodulesError::InvalidPath {
                path: path.to_string(),
                reason: "submodule path must not reference '.git' or '.libra'",
            });
        }
    }
    Ok(())
}

/// Validate a submodule URL (rejecting NUL/newlines and option-injection leading `-`).
pub fn validate_submodule_url(url: &str) -> Result<(), GitmodulesError> {
    if url.trim().is_empty() {
        return Err(GitmodulesError::InvalidUrl {
            url: url.to_string(),
            reason: "submodule url must not be empty",
        });
    }
    if url.contains('\0') || url.contains('\n') || url.contains('\r') {
        return Err(GitmodulesError::InvalidUrl {
            url: url.to_string(),
            reason: "submodule url must not contain control characters",
        });
    }
    if url.trim_start().starts_with('-') {
        return Err(GitmodulesError::InvalidUrl {
            url: url.to_string(),
            reason: "submodule url must not start with '-'",
        });
    }
    Ok(())
}

/// Verify that no existing path component along `rel_path` inside `workdir` is
/// a symlink, preventing symlink traversal out of the superproject worktree.
pub fn validate_submodule_path_in_worktree(
    workdir: &Path,
    rel_path: &str,
) -> Result<PathBuf, GitmodulesError> {
    let normalized = normalize_submodule_path(rel_path);
    validate_submodule_path(&normalized)?;
    let mut cursor = workdir.to_path_buf();
    for component in normalized.split('/') {
        cursor.push(component);
        match fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(GitmodulesError::InvalidPath {
                    path: normalized,
                    reason: "submodule path traverses a symlink inside the working tree",
                });
            }
            Ok(_) => {}
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    || err.kind() == io::ErrorKind::NotADirectory =>
            {
                break;
            }
            Err(source) => {
                return Err(GitmodulesError::Io {
                    path: cursor,
                    source,
                });
            }
        }
    }
    Ok(workdir.join(&normalized))
}

/// Resolve a relative submodule URL (`./foo`, `../bar`, `..\bar`) against the
/// superproject's remote URL, matching Git's `relative_url` rules.
pub fn resolve_relative_url(superproject_url: Option<&str>, submodule_url: &str) -> String {
    let is_relative = matches!(submodule_url, "." | "..")
        || submodule_url.starts_with("./")
        || submodule_url.starts_with("../")
        || submodule_url.starts_with(".\\")
        || submodule_url.starts_with("..\\");
    if !is_relative {
        return submodule_url.to_string();
    }
    let Some(base) = superproject_url.filter(|s| !s.trim().is_empty()) else {
        return submodule_url.to_string();
    };
    let trimmed_base = base.trim_end_matches(['/', '\\']);
    let relative = submodule_url.replace('\\', "/");

    // Scheme-based URL (file://, https://, http://, ssh://).
    if let Some(scheme_pos) = trimmed_base.find("://") {
        let prefix_end = scheme_pos + 3;
        let scheme_prefix = &trimmed_base[..prefix_end];
        let rest = &trimmed_base[prefix_end..];
        if scheme_prefix.eq_ignore_ascii_case("file://") {
            let Some(slash_idx) = rest.find('/') else {
                let resolved = resolve_posix_segments("", &relative);
                return format!("{scheme_prefix}{rest}/{resolved}");
            };
            if slash_idx == 0 {
                let resolved = resolve_posix_segments(rest, &relative);
                return format!("{scheme_prefix}{resolved}");
            }
            // A file URL host is an authority, not a removable path segment:
            // `file://server/share/repo` must clamp at the share root.
            let authority = &rest[..slash_idx];
            let path_part = &rest[slash_idx..];
            let resolved = resolve_posix_segments_clamped(path_part, &relative, 1);
            return format!("{scheme_prefix}{authority}{resolved}");
        }
        if let Some(slash_idx) = rest.find('/') {
            let authority = &rest[..slash_idx];
            let path_part = &rest[slash_idx..];
            let resolved = resolve_posix_segments(path_part, &relative);
            return format!("{scheme_prefix}{authority}{resolved}");
        }
        let resolved = resolve_posix_segments("", &relative);
        return format!("{scheme_prefix}{rest}{resolved}");
    }

    // SCP-like SSH syntax: `[user@]host:path` (only when ':' precedes any '/'
    // and the prefix is not a Windows drive letter such as `C:\`).
    if let Some(colon_idx) = trimmed_base.find(':') {
        let before_colon = &trimmed_base[..colon_idx];
        let is_windows_drive =
            before_colon.len() == 1 && before_colon.as_bytes()[0].is_ascii_alphabetic();
        if !is_windows_drive && !before_colon.contains(['/', '\\']) {
            let host_prefix = &trimmed_base[..=colon_idx];
            let path_part = &trimmed_base[colon_idx + 1..];
            let resolved = resolve_posix_segments(path_part, &relative);
            let resolved = resolved.strip_prefix('/').unwrap_or(&resolved);
            return format!("{host_prefix}{resolved}");
        }
    }

    // Plain local filesystem path, including Windows drive and UNC spellings.
    resolve_local_path_segments(trimmed_base, &relative)
}

fn resolve_posix_segments(base_path: &str, relative: &str) -> String {
    resolve_posix_segments_clamped(base_path, relative, 0)
}

fn resolve_posix_segments_clamped(
    base_path: &str,
    relative: &str,
    minimum_root_parts: usize,
) -> String {
    let base_path = base_path.replace('\\', "/");
    let relative = relative.replace('\\', "/");
    let leading_slash = base_path.starts_with('/');
    let mut parts: Vec<&str> = base_path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    // A Windows drive segment inside file:///C:/... is a root component and
    // must never be popped by `..`.
    let drive_root = leading_slash
        && parts
            .first()
            .is_some_and(|part| is_windows_drive_segment(part));
    let floor = parts
        .len()
        .min(minimum_root_parts.max(usize::from(drive_root)));
    for segment in relative.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.len() > floor {
                    parts.pop();
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if leading_slash {
        format!("/{joined}")
    } else {
        joined
    }
}

fn resolve_local_path_segments(base_path: &str, relative: &str) -> String {
    let base_path = base_path.replace('\\', "/");
    let relative = relative.replace('\\', "/");

    let (prefix, rest, minimum_root_parts): (String, &str, usize) =
        if let Some(rest) = base_path.strip_prefix("//") {
            let root_parts = rest
                .split('/')
                .filter(|part| !part.is_empty() && *part != ".")
                .count();
            ("//".to_string(), rest, root_parts.min(2))
        } else if base_path.len() >= 2
            && base_path.as_bytes()[0].is_ascii_alphabetic()
            && base_path.as_bytes()[1] == b':'
        {
            let rest = base_path[2..].trim_start_matches('/');
            (format!("{}/", &base_path[..2]), rest, 0)
        } else if let Some(rest) = base_path.strip_prefix('/') {
            ("/".to_string(), rest, 0)
        } else {
            (String::new(), base_path.as_str(), 0)
        };

    let mut parts: Vec<&str> = rest
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let floor = parts.len().min(minimum_root_parts);
    for segment in relative.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.len() > floor {
                    parts.pop();
                }
            }
            other => parts.push(other),
        }
    }
    format!("{prefix}{}", parts.join("/"))
}

fn is_windows_drive_segment(segment: &str) -> bool {
    segment.len() == 2
        && segment.as_bytes()[0].is_ascii_alphabetic()
        && segment.as_bytes()[1] == b':'
}

/// Infer a default submodule path from its URL (matching `git submodule add <url>`).
pub fn infer_submodule_path_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches(['/', '\\']);
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let last = trimmed.rsplit(['/', '\\', ':']).next()?.trim();
    if last.is_empty() || last == "." || last == ".." {
        return None;
    }
    Some(last.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_gitmodules_ini() {
        let raw = "\
[submodule \"libs/foo\"]
\tpath = libs/foo
\turl = https://example.com/foo.git
\tbranch = main
\tshallow = true
\tupdate = rebase
\tignore = dirty
[submodule \"bar\"]
\tpath = bar
\turl = ../bar.git
";
        let parsed = Gitmodules::parse(raw).expect("parse valid .gitmodules");
        assert_eq!(parsed.entries().len(), 2);
        let foo = parsed.find_by_path("libs/foo").expect("find foo");
        assert_eq!(foo.name, "libs/foo");
        assert_eq!(foo.url, "https://example.com/foo.git");
        assert_eq!(foo.branch.as_deref(), Some("main"));
        assert_eq!(foo.shallow, Some(true));
        assert_eq!(foo.update.as_deref(), Some("rebase"));
        assert_eq!(foo.ignore.as_deref(), Some("dirty"));

        let serialized = parsed.to_ini_string();
        let reparsed = Gitmodules::parse(&serialized).expect("reparse serialized .gitmodules");
        assert_eq!(parsed, reparsed);
    }

    #[test]
    fn rejects_unsafe_paths_names_and_urls() {
        for bad_path in [
            "",
            "/etc/passwd",
            "../escape",
            "a/../b",
            ".git",
            "foo/.git/hooks",
            ".libra",
            "sub/.libra/config",
            "C:\\windows\\system32",
        ] {
            assert!(
                validate_submodule_path(bad_path).is_err(),
                "path '{bad_path}' must be rejected"
            );
        }
        for bad_name in ["", "../evil", ".git", ".libra", "-dash", "a/../../b"] {
            assert!(
                validate_submodule_name(bad_name).is_err(),
                "name '{bad_name}' must be rejected"
            );
        }
        for bad_url in ["", "--upload-pack=evil", " -u evil"] {
            assert!(
                validate_submodule_url(bad_url).is_err(),
                "url '{bad_url}' must be rejected"
            );
        }
    }

    #[test]
    fn resolves_relative_urls_across_schemes() {
        assert_eq!(
            resolve_relative_url(Some("file:///tmp/work/super"), "../sub"),
            "file:///tmp/work/sub"
        );
        assert_eq!(
            resolve_relative_url(Some("https://example.com/org/super.git"), "../sub.git"),
            "https://example.com/org/sub.git"
        );
        assert_eq!(
            resolve_relative_url(Some("git@example.com:org/super.git"), "../sub.git"),
            "git@example.com:org/sub.git"
        );
        assert_eq!(
            resolve_relative_url(Some("/tmp/work/super"), "./nested/sub"),
            "/tmp/work/super/nested/sub"
        );
        assert_eq!(
            resolve_relative_url(
                Some("https://example.com/org/super.git"),
                "https://other.example/sub.git"
            ),
            "https://other.example/sub.git"
        );
        assert_eq!(
            resolve_relative_url(Some(r"C:\work\super"), "../sub"),
            "C:/work/sub"
        );
        assert_eq!(
            resolve_relative_url(Some(r"C:\work\super"), r"..\sub"),
            "C:/work/sub"
        );
        assert_eq!(
            resolve_relative_url(Some(r"\\srv\share\org\super"), "../sub"),
            "//srv/share/org/sub"
        );
        assert_eq!(
            resolve_relative_url(Some("//srv/share/org/super"), "../sub"),
            "//srv/share/org/sub"
        );
        assert_eq!(
            resolve_relative_url(Some(r"\\srv\share\org\super"), "../../../sub"),
            "//srv/share/sub"
        );
        assert_eq!(
            resolve_relative_url(Some("C:/work/super"), "../../../sub"),
            "C:/sub"
        );
        assert_eq!(
            resolve_relative_url(Some("file://server/share/org/super"), "../sub"),
            "file://server/share/org/sub"
        );
        assert_eq!(
            resolve_relative_url(Some("file://server/share"), "../sub"),
            "file://server/share/sub"
        );
    }

    #[test]
    fn infers_submodule_path_from_windows_and_scp_urls() {
        assert_eq!(
            infer_submodule_path_from_url(r"C:\work\sub.git"),
            Some("sub".to_string())
        );
        assert_eq!(
            infer_submodule_path_from_url(r"\\srv\share\sub.git"),
            Some("sub".to_string())
        );
        assert_eq!(
            infer_submodule_path_from_url("git@example.com:org/sub.git"),
            Some("sub".to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_traversal_in_worktree() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let worktree = dir.path().join("wt");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&worktree).expect("mkdir wt");
        fs::create_dir_all(&outside).expect("mkdir outside");
        symlink(&outside, worktree.join("linkdir")).expect("symlink");

        assert!(validate_submodule_path_in_worktree(&worktree, "linkdir/sub").is_err());
        assert!(validate_submodule_path_in_worktree(&worktree, "real/sub").is_ok());
    }

    #[test]
    fn write_to_worktree_atomically_creates_and_replaces_regular_gitmodules() {
        let dir = tempfile::tempdir().expect("tempdir");
        let worktree = dir.path();

        let mut gm = Gitmodules::default();
        gm.upsert(SubmoduleEntry::new(
            "libs/foo",
            "libs/foo",
            "https://example.com/foo.git",
        ))
        .expect("upsert foo");
        gm.write_to_worktree(worktree)
            .expect("write initial .gitmodules");

        let loaded = Gitmodules::load_from_worktree(worktree).expect("load initial .gitmodules");
        assert_eq!(loaded, gm);

        gm.upsert(SubmoduleEntry::new(
            "libs/bar",
            "libs/bar",
            "https://example.com/bar.git",
        ))
        .expect("upsert bar");
        gm.write_to_worktree(worktree)
            .expect("atomically replace existing .gitmodules");

        let reloaded = Gitmodules::load_from_worktree(worktree).expect("reload .gitmodules");
        assert_eq!(reloaded, gm);

        let leftover_temps: Vec<_> = fs::read_dir(worktree)
            .expect("read_dir worktree")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".gitmodules.tmp.")
            })
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "no leftover temp files should remain after atomic .gitmodules write"
        );
    }

    #[test]
    fn write_to_worktree_rejects_directory_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir(dir.path().join(GITMODULES_FILE)).expect("mkdir .gitmodules");

        let mut gm = Gitmodules::default();
        gm.upsert(SubmoduleEntry::new(
            "sub",
            "sub",
            "https://example.com/sub.git",
        ))
        .expect("upsert sub");
        let err = gm
            .write_to_worktree(dir.path())
            .expect_err("directory .gitmodules must be rejected");
        assert!(matches!(err, GitmodulesError::InvalidPath { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn write_and_load_from_worktree_reject_symlink_gitmodules_without_touching_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let worktree = dir.path().join("wt");
        let outside = dir.path().join("outside-secret.txt");
        fs::create_dir_all(&worktree).expect("mkdir wt");
        fs::write(&outside, "original-outside-content\n").expect("write outside");
        symlink(&outside, worktree.join(GITMODULES_FILE)).expect("symlink .gitmodules");

        let mut gm = Gitmodules::default();
        gm.upsert(SubmoduleEntry::new(
            "sub",
            "sub",
            "https://example.com/sub.git",
        ))
        .expect("upsert sub");

        let write_err = gm
            .write_to_worktree(&worktree)
            .expect_err("symlink .gitmodules write must fail closed");
        assert!(matches!(write_err, GitmodulesError::InvalidPath { .. }));
        assert_eq!(
            fs::read_to_string(&outside).expect("read outside"),
            "original-outside-content\n",
            "external symlink target must remain untouched"
        );

        let load_err = Gitmodules::load_from_worktree(&worktree)
            .expect_err("symlink .gitmodules load must fail closed");
        assert!(matches!(load_err, GitmodulesError::InvalidPath { .. }));

        let leftover_temps: Vec<_> = fs::read_dir(&worktree)
            .expect("read_dir worktree")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".gitmodules.tmp.")
            })
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "failed symlink write must not leave temporary files behind"
        );
    }
}

//! Attribute matching for committed tree snapshots and bare repositories.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

use ignore::{
    Match,
    gitignore::{Gitignore, GitignoreBuilder},
};

use crate::utils::attributes::AttributeState;

pub const GIT_ATTRIBUTES_FILE: &str = ".gitattributes";
pub const LIBRA_ATTRIBUTES_FILE: &str = ".libra_attributes";

/// One attributes file loaded from a committed tree or worktree.
#[derive(Debug, Clone)]
pub struct TreeAttributeSource {
    pub path: PathBuf,
    pub contents: Vec<u8>,
}

#[derive(Debug, Clone)]
struct TreeAttrAssignment {
    name: String,
    state: AttributeState,
}

struct TreeAttrRule {
    matcher: Gitignore,
    assignments: Vec<TreeAttrAssignment>,
    base: PathBuf,
    macro_def: Option<String>,
}

/// General Git-compatible attribute matcher for tree snapshots and bare
/// repositories (evaluating global attributes, tree/worktree `.gitattributes` /
/// `.libra_attributes`, and `<git-dir>/info/attributes` in exact Git
/// precedence order without requiring a working tree).
pub struct TreeAttributeMatcher {
    case_insensitive: bool,
    global_rules: Vec<TreeAttrRule>,
    rules_by_dir: BTreeMap<PathBuf, Vec<TreeAttrRule>>,
    info_rules: Vec<TreeAttrRule>,
    macros: HashMap<String, Vec<TreeAttrAssignment>>,
}

impl TreeAttributeMatcher {
    /// Build a matcher from tree/worktree attribute sources only.
    pub fn from_sources(sources: &[TreeAttributeSource]) -> Self {
        Self::from_sources_with_layers_and_case(
            sources,
            None,
            None,
            current_attribute_case_insensitive(),
        )
    }

    /// Build a matcher with optional low-precedence global attributes
    /// (`core.attributesFile` / XDG) and high-precedence repo info attributes
    /// (`<git-dir>/info/attributes`).
    pub fn from_sources_with_layers(
        sources: &[TreeAttributeSource],
        global_contents: Option<&[u8]>,
        info_contents: Option<&[u8]>,
    ) -> Self {
        Self::from_sources_with_layers_and_case(
            sources,
            global_contents,
            info_contents,
            current_attribute_case_insensitive(),
        )
    }

    /// Build a matcher with an explicit case-sensitivity policy, used by tests
    /// and callers that already resolved `core.ignorecase`.
    pub fn from_sources_with_layers_and_case(
        sources: &[TreeAttributeSource],
        global_contents: Option<&[u8]>,
        info_contents: Option<&[u8]>,
        case_insensitive: bool,
    ) -> Self {
        let root_base = synthetic_base(Path::new(""));
        let global_rules = global_contents
            .map(|bytes| parse_tree_attribute_rules(bytes, &root_base, case_insensitive))
            .unwrap_or_default();
        let info_rules = info_contents
            .map(|bytes| parse_tree_attribute_rules(bytes, &root_base, case_insensitive))
            .unwrap_or_default();

        let mut sorted = sources.iter().collect::<Vec<_>>();
        sorted.sort_by(|left, right| {
            source_dir(&left.path)
                .cmp(&source_dir(&right.path))
                .then_with(|| source_rank(&left.path).cmp(&source_rank(&right.path)))
                .then_with(|| left.path.cmp(&right.path))
        });

        let mut rules_by_dir: BTreeMap<PathBuf, Vec<TreeAttrRule>> = BTreeMap::new();
        for source in sorted {
            if !is_tree_attribute_file(&source.path) {
                continue;
            }
            let dir = source_dir(&source.path);
            let base = synthetic_base(&dir);
            let parsed = parse_tree_attribute_rules(&source.contents, &base, case_insensitive);
            if !parsed.is_empty() {
                rules_by_dir
                    .entry(tree_dir_key(&dir, case_insensitive))
                    .or_default()
                    .extend(parsed);
            }
        }

        // Collect macro definitions from root-level, global, and info sources
        // (highest precedence last wins, plus built-in `binary` macro).
        let mut macros = HashMap::new();
        macros.insert(
            "binary".to_string(),
            ["diff", "merge", "text"]
                .into_iter()
                .map(|name| TreeAttrAssignment {
                    name: name.to_string(),
                    state: AttributeState::Unset,
                })
                .collect(),
        );
        for rule in &global_rules {
            if let Some(name) = &rule.macro_def {
                macros.insert(name.clone(), rule.assignments.clone());
            }
        }
        if let Some(root_rules) = rules_by_dir.get(&tree_dir_key(Path::new(""), case_insensitive)) {
            for rule in root_rules {
                if let Some(name) = &rule.macro_def {
                    macros.insert(name.clone(), rule.assignments.clone());
                }
            }
        }
        for rule in &info_rules {
            if let Some(name) = &rule.macro_def {
                macros.insert(name.clone(), rule.assignments.clone());
            }
        }

        Self {
            case_insensitive,
            global_rules,
            rules_by_dir,
            info_rules,
            macros,
        }
    }

    /// Evaluate the effective [`AttributeState`] of `attr` for `path`.
    pub fn attribute_state(&self, path: &Path, attr: &str) -> AttributeState {
        let states = self.all_attribute_states(path);
        states
            .get(attr)
            .cloned()
            .unwrap_or(AttributeState::Unspecified)
    }

    /// Evaluate all decided attributes for `path` (lowest -> highest precedence:
    /// global -> root tree -> deeper subdirs -> `<git-dir>/info/attributes`).
    pub fn all_attribute_states(&self, path: &Path) -> BTreeMap<String, AttributeState> {
        let absolute = synthetic_path(path);
        let mut ordered_rule_slices: Vec<&[TreeAttrRule]> = Vec::new();
        if !self.global_rules.is_empty() {
            ordered_rule_slices.push(&self.global_rules);
        }
        for dir in ancestor_dirs(path) {
            if let Some(rules) = self
                .rules_by_dir
                .get(&tree_dir_key(&dir, self.case_insensitive))
            {
                ordered_rule_slices.push(rules);
            }
        }
        if !self.info_rules.is_empty() {
            ordered_rule_slices.push(&self.info_rules);
        }

        // Apply highest-precedence rules first (reverse order) with
        // first-decided-wins semantics, matching Git `attr.c`.
        let mut decided: BTreeMap<String, AttributeState> = BTreeMap::new();
        for rules in ordered_rule_slices.into_iter().rev() {
            for rule in rules.iter().rev() {
                if rule.macro_def.is_some() {
                    continue;
                }
                let candidate =
                    tree_attribute_candidate(&absolute, &rule.base, self.case_insensitive);
                if matches!(rule.matcher.matched(&candidate, false), Match::None) {
                    continue;
                }
                apply_tree_assignments(&rule.assignments, &self.macros, &mut decided);
            }
        }
        decided
    }

    /// Return whether `export-ignore` is set (or given a value) for `path`.
    pub fn is_export_ignored(&self, path: &Path) -> bool {
        matches!(
            self.attribute_state(path, "export-ignore"),
            AttributeState::Set | AttributeState::Value(_)
        )
    }

    /// Return whether `export-subst` is set (or given a value) for `path`.
    pub fn is_export_subst(&self, path: &Path) -> bool {
        matches!(
            self.attribute_state(path, "export-subst"),
            AttributeState::Set | AttributeState::Value(_)
        )
    }
}

fn apply_tree_assignments(
    assignments: &[TreeAttrAssignment],
    macros: &HashMap<String, Vec<TreeAttrAssignment>>,
    decided: &mut BTreeMap<String, AttributeState>,
) {
    // Within a single line, later tokens override earlier tokens, so iterate in
    // reverse with first-decided-wins + bounded macro expansion.
    let mut pending: Vec<Vec<TreeAttrAssignment>> =
        vec![assignments.iter().rev().cloned().collect()];
    let mut expansions = 0usize;
    while let Some(items) = pending.pop() {
        let mut iter = items.into_iter();
        while let Some(assignment) = iter.next() {
            if decided.contains_key(&assignment.name) {
                continue;
            }
            let expands = matches!(assignment.state, AttributeState::Set)
                && macros.contains_key(&assignment.name)
                && expansions < 64;
            decided.insert(assignment.name.clone(), assignment.state.clone());
            if expands && let Some(body) = macros.get(&assignment.name) {
                expansions += 1;
                let rest: Vec<TreeAttrAssignment> = iter.collect();
                pending.push(rest);
                pending.push(body.iter().rev().cloned().collect());
                break;
            }
        }
    }
}

/// Matcher for `export-ignore` rules in tree attributes.
pub struct ExportIgnoreMatcher {
    inner: TreeAttributeMatcher,
}

impl ExportIgnoreMatcher {
    pub fn from_sources(sources: &[TreeAttributeSource]) -> Self {
        Self {
            inner: TreeAttributeMatcher::from_sources(sources),
        }
    }

    pub fn from_matcher(inner: TreeAttributeMatcher) -> Self {
        Self { inner }
    }

    pub fn is_ignored(&self, path: &Path) -> bool {
        self.inner.is_export_ignored(path)
    }
}

pub fn is_tree_attribute_file(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some(GIT_ATTRIBUTES_FILE | LIBRA_ATTRIBUTES_FILE)
    )
}

fn parse_tree_attribute_rules(
    bytes: &[u8],
    base: &Path,
    case_insensitive: bool,
) -> Vec<TreeAttrRule> {
    let mut rules = Vec::new();
    for line in String::from_utf8_lossy(bytes).lines() {
        let raw_trimmed = line.trim_end_matches('\r').trim_start();
        // Per gitattributes(5), negative patterns (`!pattern`) are ignored.
        if raw_trimmed.is_empty() || raw_trimmed.starts_with('#') || raw_trimmed.starts_with('!') {
            continue;
        }
        let Some(tokens) = split_attribute_line(line) else {
            continue;
        };
        if tokens.len() < 2 {
            continue;
        }
        let pattern = &tokens[0];
        let assignments: Vec<TreeAttrAssignment> = tokens[1..]
            .iter()
            .filter_map(|token| parse_attr_assignment(token))
            .collect();
        if assignments.is_empty() {
            continue;
        }

        let macro_def = pattern
            .strip_prefix("[attr]")
            .filter(|name| !name.is_empty())
            .map(str::to_string);

        // Directory-only patterns (trailing `/`) are ignored in gitattributes(5).
        if macro_def.is_none() && pattern.ends_with('/') {
            continue;
        }

        let matcher = if macro_def.is_some() {
            match compile_attribute_pattern("\u{0}never-match", base, case_insensitive) {
                Some(m) => m,
                None => continue,
            }
        } else {
            match compile_attribute_pattern(pattern, base, case_insensitive) {
                Some(m) => m,
                None => continue,
            }
        };

        rules.push(TreeAttrRule {
            matcher,
            assignments,
            base: base.to_path_buf(),
            macro_def,
        });
    }
    rules
}

fn parse_attr_assignment(token: &str) -> Option<TreeAttrAssignment> {
    let (name, state) = if let Some(name) = token.strip_prefix('-') {
        (name, AttributeState::Unset)
    } else if let Some(name) = token.strip_prefix('!') {
        (name, AttributeState::Unspecified)
    } else if let Some((name, value)) = token.split_once('=') {
        (name, AttributeState::Value(value.to_string()))
    } else {
        (token, AttributeState::Set)
    };
    (!name.is_empty()).then(|| TreeAttrAssignment {
        name: name.to_string(),
        state,
    })
}

fn split_attribute_line(line: &str) -> Option<Vec<String>> {
    let line = line.trim_end_matches('\r');
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for ch in trimmed.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if escaped {
        current.push('\\');
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    (!tokens.is_empty()).then_some(tokens)
}

fn compile_attribute_pattern(
    pattern: &str,
    base: &Path,
    case_insensitive: bool,
) -> Option<Gitignore> {
    let root = if cfg!(windows) {
        crate::utils::util::strip_verbatim_prefix(base)
    } else {
        base.to_path_buf()
    };
    let mut builder = GitignoreBuilder::new(root);
    if builder.case_insensitive(case_insensitive).is_err() {
        return None;
    }
    if builder.add_line(None, pattern).is_err() {
        return None;
    }
    builder.build().ok()
}

fn source_dir(path: &Path) -> PathBuf {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new(""))
        .to_path_buf()
}

fn source_rank(path: &Path) -> u8 {
    match path.file_name().and_then(|name| name.to_str()) {
        Some(GIT_ATTRIBUTES_FILE) => 0,
        Some(LIBRA_ATTRIBUTES_FILE) => 1,
        _ => 2,
    }
}

fn current_attribute_case_insensitive() -> bool {
    let dir = crate::utils::util::try_working_dir()
        .or_else(|_| crate::utils::util::try_get_storage_path(None));
    match dir {
        Ok(dir) => crate::utils::path_case::effective_ignore_case_for_dir_sync(&dir)
            .unwrap_or(cfg!(windows)),
        Err(_) => cfg!(windows),
    }
}

fn tree_attribute_candidate(path: &Path, base: &Path, case_insensitive: bool) -> PathBuf {
    let root = if cfg!(windows) {
        crate::utils::util::strip_verbatim_prefix(base)
    } else {
        base.to_path_buf()
    };
    let raw = if cfg!(windows) {
        crate::utils::util::strip_verbatim_prefix(path)
    } else {
        path.to_path_buf()
    };
    let suffix = if case_insensitive || cfg!(windows) {
        crate::utils::util::strip_prefix_case_insensitive(&raw, &root)
    } else {
        raw.strip_prefix(&root).ok().map(Path::to_path_buf)
    };
    match suffix {
        Some(suffix) if suffix.as_os_str().is_empty() => root,
        Some(suffix) => root.join(suffix),
        None => raw,
    }
}

fn tree_dir_key(dir: &Path, case_insensitive: bool) -> PathBuf {
    if case_insensitive {
        PathBuf::from(crate::utils::path_case::fold_path_key(
            &dir.to_string_lossy(),
        ))
    } else {
        dir.to_path_buf()
    }
}

fn ancestor_dirs(path: &Path) -> Vec<PathBuf> {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let mut dirs = vec![PathBuf::new()];
    let mut current = PathBuf::new();
    for component in parent.components() {
        current.push(component.as_os_str());
        dirs.push(current.clone());
    }
    dirs
}

fn synthetic_root() -> PathBuf {
    std::env::temp_dir().join("libra-archive-tree-attributes")
}

fn synthetic_base(dir: &Path) -> PathBuf {
    synthetic_root().join(dir)
}

fn synthetic_path(path: &Path) -> PathBuf {
    synthetic_root().join(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(path: &str, contents: &str) -> TreeAttributeSource {
        TreeAttributeSource {
            path: PathBuf::from(path),
            contents: contents.as_bytes().to_vec(),
        }
    }

    #[test]
    fn export_ignore_uses_tree_source_precedence() {
        let matcher = ExportIgnoreMatcher::from_sources(&[
            source(".gitattributes", "*.txt export-ignore\n"),
            source("dir/.libra_attributes", "visible.txt -export-ignore\n"),
        ]);

        assert!(matcher.is_ignored(Path::new("secret.txt")));
        assert!(!matcher.is_ignored(Path::new("dir/visible.txt")));
    }

    #[test]
    fn tree_attribute_matcher_handles_basename_layers_export_subst_and_macros() {
        let matcher = TreeAttributeMatcher::from_sources_with_layers(
            &[
                source(
                    ".gitattributes",
                    "[attr]custom_bin binary export-subst\na files_named_a\n*.txt export-subst tag=tree\nbin.dat custom_bin\n",
                ),
                source("sub/.gitattributes", "override.txt -export-subst\n"),
            ],
            Some(b"*.txt tag=global global_only\n"),
            Some(b"info.txt tag=info files_named_a\n"),
        );

        // Basename pattern `a` matches `a` and `a/a`, NOT `a/b` or `b`.
        assert_eq!(
            matcher.attribute_state(Path::new("a/a"), "files_named_a"),
            AttributeState::Set
        );
        assert_eq!(
            matcher.attribute_state(Path::new("a/b"), "files_named_a"),
            AttributeState::Unspecified
        );
        assert_eq!(
            matcher.attribute_state(Path::new("b"), "files_named_a"),
            AttributeState::Unspecified
        );

        // Layer precedence: info > subdir > root tree > global.
        assert_eq!(
            matcher.attribute_state(Path::new("notes.txt"), "tag"),
            AttributeState::Value("tree".to_string())
        );
        assert_eq!(
            matcher.attribute_state(Path::new("notes.txt"), "global_only"),
            AttributeState::Set
        );
        assert_eq!(
            matcher.attribute_state(Path::new("info.txt"), "tag"),
            AttributeState::Value("info".to_string())
        );
        assert!(matcher.is_export_subst(Path::new("notes.txt")));
        assert!(!matcher.is_export_subst(Path::new("sub/override.txt")));

        // Macro expansion (`custom_bin` -> `binary` -> `-diff -merge -text`, plus `export-subst`).
        assert!(matcher.is_export_subst(Path::new("bin.dat")));
        assert_eq!(
            matcher.attribute_state(Path::new("bin.dat"), "text"),
            AttributeState::Unset
        );
    }

    #[test]
    fn tree_attribute_matcher_honors_case_insensitive_mode() {
        let root_sources = [source(".gitattributes", "*.txt tag=tree\n")];
        let sensitive = TreeAttributeMatcher::from_sources_with_layers_and_case(
            &root_sources,
            None,
            None,
            false,
        );
        assert_eq!(
            sensitive.attribute_state(Path::new("NOTES.TXT"), "tag"),
            AttributeState::Unspecified
        );

        let insensitive = TreeAttributeMatcher::from_sources_with_layers_and_case(
            &root_sources,
            None,
            None,
            true,
        );
        assert_eq!(
            insensitive.attribute_state(Path::new("NOTES.TXT"), "tag"),
            AttributeState::Value("tree".to_string())
        );

        let nested_sources = [source("sub/.gitattributes", "*.txt tag=nested\n")];
        let nested_sensitive = TreeAttributeMatcher::from_sources_with_layers_and_case(
            &nested_sources,
            None,
            None,
            false,
        );
        assert_eq!(
            nested_sensitive.attribute_state(Path::new("SUB/NOTES.TXT"), "tag"),
            AttributeState::Unspecified
        );
        let nested_insensitive = TreeAttributeMatcher::from_sources_with_layers_and_case(
            &nested_sources,
            None,
            None,
            true,
        );
        assert_eq!(
            nested_insensitive.attribute_state(Path::new("SUB/NOTES.TXT"), "tag"),
            AttributeState::Value("nested".to_string())
        );
    }
}

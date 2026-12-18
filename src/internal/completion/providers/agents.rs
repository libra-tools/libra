//! Read-only contextual agent-name completion provider (CP-12).
//!
//! Distinguishes supported agents (`agent enable` / `agent add`), currently enabled/installed
//! agents (`agent disable` / `agent remove`), observed agents in repository capture history
//! (`agent session list --agent`), importable agents (`agent import --agent`), launchable
//! review/investigate agents, skill providers, and external RPC trust slugs.
//!
//! Never executes external agent binaries, runs hooks, or writes configuration files.

use std::{
    collections::BTreeSet,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

use clap_complete::engine::CompletionCandidate;
use sea_orm::{ConnectionTrait, Statement};

use crate::internal::{
    ai::observed_agents::{
        adapter::AgentKind,
        registry::{launchable_investigate_slugs, launchable_review_slugs, supported_slugs},
        trust::PROVIDER_EXPORTER_TRUST_SLUGS,
    },
    completion::context::{
        CompletionContext, DiscoveredRepo, MAX_CANDIDATES, RepoStorageBackend, candidate_with_help,
        current_prefix, finalize_candidates, maybe_apply_test_delay, sqlite_has_table,
    },
    db::schema::DatabaseRole,
};

/// Importable agent CLI slugs accepted by `libra agent import --agent`.
const IMPORT_AGENT_SLUGS: &[&str] = &["claude-code", "codex", "opencode", "hermes", "pi"];

/// All known `AgentKind` CLI slugs.
const ALL_KNOWN_AGENT_SLUGS: &[&str] = &[
    "claude-code",
    "cursor",
    "codex",
    "gemini",
    "opencode",
    "copilot",
    "factory-ai",
    "grok",
    "hermes",
    "pi",
];

/// Maximum settings file bytes inspected while probing hook installation read-only.
const MAX_SETTINGS_PROBE_BYTES: u64 = 256 * 1024;

/// Contextual agent-name completion mode attached to a CLI argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentCompletionMode {
    /// `agent enable --agent` and positional alias `agent add`: supported installable agents.
    EnableSupported,
    /// `agent disable --agent` and positional alias `agent remove`: currently enabled/installed
    /// removable agents (supported agents + uninstall-only `gemini`).
    DisableInstalled,
    /// `agent import --agent`: importable agent providers.
    Importable,
    /// `agent session list --agent`: observed agents recorded in the repository's capture DB.
    ObservedSessions,
    /// `agent skill search/list --provider`: observed + supported providers.
    SkillSearchProvider,
    /// `agent skill registry --provider`: all known `AgentKind` slugs.
    SkillRegistryProvider,
    /// `review --agent`: launchable review agents.
    LaunchableReview,
    /// `investigate start --agent`: launchable investigate agents.
    LaunchableInvestigate,
    /// `agent rpc trust/untrust <slug>`: trusted/configured external RPC slugs + provider exporters.
    RpcTrustSlug,
    /// `agent rpc invoke <slug>`: configured/trusted external RPC slugs from repo config.
    RpcInvokeSlug,
}

/// Entry point invoked by [`crate::internal::completion::registry`] for agent-name selectors.
pub fn complete_agents(
    ctx: &CompletionContext,
    mode: AgentCompletionMode,
    current: &std::ffi::OsStr,
) -> Vec<CompletionCandidate> {
    maybe_apply_test_delay();
    if ctx.is_expired() {
        return Vec::new();
    }
    let Some(prefix) = current_prefix(current) else {
        return Vec::new();
    };

    match mode {
        AgentCompletionMode::EnableSupported => {
            let repo = ctx.discover_repo();
            let project_root = repo
                .as_ref()
                .map(|r| r.workdir.as_path())
                .or_else(|| ctx.effective_cwd());
            let out: Vec<CompletionCandidate> = supported_slugs()
                .into_iter()
                .map(|slug| {
                    let installed = is_agent_hooks_installed_readonly(slug, project_root);
                    let help = if installed {
                        "supported agent (enabled)"
                    } else {
                        "supported agent"
                    };
                    candidate_with_help(slug.to_string(), Some(help))
                })
                .collect();
            finalize_candidates(out, prefix, false)
        }
        AgentCompletionMode::DisableInstalled => {
            let repo = ctx.discover_repo();
            let project_root = repo
                .as_ref()
                .map(|r| r.workdir.as_path())
                .or_else(|| ctx.effective_cwd());
            let mut removable: Vec<&str> = supported_slugs();
            if !removable.contains(&"gemini") {
                removable.push("gemini");
            }
            let out: Vec<CompletionCandidate> = removable
                .into_iter()
                .filter(|slug| is_agent_hooks_installed_readonly(slug, project_root))
                .map(|slug| candidate_with_help(slug.to_string(), Some("enabled agent")))
                .collect();
            finalize_candidates(out, prefix, false)
        }
        AgentCompletionMode::Importable => {
            let out: Vec<CompletionCandidate> = IMPORT_AGENT_SLUGS
                .iter()
                .map(|slug| candidate_with_help((*slug).to_string(), Some("importable agent")))
                .collect();
            finalize_candidates(out, prefix, false)
        }
        AgentCompletionMode::ObservedSessions => {
            let Some(repo) = ctx.discover_repo() else {
                return Vec::new();
            };
            let observed = load_observed_session_agents(ctx, &repo);
            let out: Vec<CompletionCandidate> = observed
                .into_iter()
                .map(|slug| candidate_with_help(slug, Some("observed agent")))
                .collect();
            finalize_candidates(out, prefix, false)
        }
        AgentCompletionMode::SkillSearchProvider => {
            let mut slugs: BTreeSet<String> =
                supported_slugs().into_iter().map(str::to_string).collect();
            if let Some(repo) = ctx.discover_repo() {
                for obs in load_observed_session_agents(ctx, &repo) {
                    slugs.insert(obs);
                }
            }
            let out = slugs
                .into_iter()
                .map(|s| candidate_with_help(s, Some("agent provider")))
                .collect();
            finalize_candidates(out, prefix, false)
        }
        AgentCompletionMode::SkillRegistryProvider => {
            let out = ALL_KNOWN_AGENT_SLUGS
                .iter()
                .map(|s| candidate_with_help((*s).to_string(), Some("agent provider")))
                .collect();
            finalize_candidates(out, prefix, false)
        }
        AgentCompletionMode::LaunchableReview => {
            let out = launchable_review_slugs()
                .into_iter()
                .map(|s| candidate_with_help(s.to_string(), Some("review agent")))
                .collect();
            finalize_candidates(out, prefix, false)
        }
        AgentCompletionMode::LaunchableInvestigate => {
            let out = launchable_investigate_slugs()
                .into_iter()
                .map(|s| candidate_with_help(s.to_string(), Some("investigate agent")))
                .collect();
            finalize_candidates(out, prefix, false)
        }
        AgentCompletionMode::RpcTrustSlug => {
            let mut slugs = BTreeSet::new();
            for exporter in PROVIDER_EXPORTER_TRUST_SLUGS {
                slugs.insert((*exporter).to_string());
            }
            if let Some(repo) = ctx.discover_repo() {
                for trusted in load_trusted_rpc_slugs(ctx, &repo, prefix) {
                    slugs.insert(trusted);
                }
            }
            let out = slugs
                .into_iter()
                .map(|s| candidate_with_help(s, Some("agent RPC / exporter")))
                .collect();
            finalize_candidates(out, prefix, false)
        }
        AgentCompletionMode::RpcInvokeSlug => {
            let Some(repo) = ctx.discover_repo() else {
                return Vec::new();
            };
            let trusted = load_trusted_rpc_slugs(ctx, &repo, prefix);
            let out = trusted
                .into_iter()
                .map(|s| candidate_with_help(s, Some("trusted RPC agent")))
                .collect();
            finalize_candidates(out, prefix, false)
        }
    }
}

/// Strictly read-only probe checking whether Libra capture hooks are installed for `slug`.
///
/// Mirrors each provider's installation markers without mutating files or executing any
/// external agent binary or hook script.
fn is_agent_hooks_installed_readonly(slug: &str, project_root: Option<&Path>) -> bool {
    match slug {
        "claude-code" => {
            let Some(root) = project_root else {
                return false;
            };
            file_contains_marker(&root.join(".claude").join("settings.json"), "libra")
        }
        "opencode" => {
            let Some(root) = project_root else {
                return false;
            };
            root.join(".opencode")
                .join("plugin")
                .join("libra-hooks.js")
                .is_file()
                || root
                    .join(".opencode")
                    .join("plugins")
                    .join("libra-hooks.js")
                    .is_file()
        }
        "pi" => {
            let Some(root) = project_root else {
                return false;
            };
            root.join(".pi")
                .join("extensions")
                .join("libra-hooks.ts")
                .is_file()
        }
        "gemini" => {
            let Some(root) = project_root else {
                return false;
            };
            file_contains_marker(&root.join(".gemini").join("settings.json"), "libra")
        }
        "codex" => {
            let Some(codex_home) = resolve_provider_home("CODEX_HOME", ".codex") else {
                return false;
            };
            file_contains_marker(&codex_home.join("hooks.json"), "libra")
        }
        "grok" => {
            let Some(grok_home) = resolve_provider_home("GROK_HOME", ".grok") else {
                return false;
            };
            let hooks_dir = grok_home.join("hooks");
            if !hooks_dir.is_dir() {
                return false;
            }
            if file_contains_marker(&hooks_dir.join("hooks.json"), "libra") {
                return true;
            }
            std::fs::read_dir(&hooks_dir)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .any(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.contains("libra"))
                })
        }
        "hermes" => {
            let Some(hermes_home) = resolve_provider_home("HERMES_HOME", ".hermes") else {
                return false;
            };
            hermes_home
                .join("plugins")
                .join("libra-hermes-capture")
                .join("plugin.yaml")
                .is_file()
        }
        _ => false,
    }
}

fn resolve_provider_home(env_var: &str, dot_subdir: &str) -> Option<PathBuf> {
    if let Some(val) = std::env::var_os(env_var)
        && !val.is_empty()
    {
        return Some(PathBuf::from(val));
    }
    if let Some(test_home) = std::env::var_os("LIBRA_TEST_HOME")
        && !test_home.is_empty()
    {
        return Some(PathBuf::from(test_home).join(dot_subdir));
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(crate::utils::util::home_dir)?;
    Some(home.join(dot_subdir))
}

fn file_contains_marker(path: &Path, marker: &str) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() == 0 {
        return false;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut text = String::new();
    if file
        .take(MAX_SETTINGS_PROBE_BYTES)
        .read_to_string(&mut text)
        .is_err()
    {
        return false;
    }
    text.contains(marker)
}

/// Load distinct observed `agent_kind` slugs recorded in the repository's capture catalog.
fn load_observed_session_agents(ctx: &CompletionContext, repo: &DiscoveredRepo) -> Vec<String> {
    ctx.block_on_bounded(async move {
        let mut slugs = BTreeSet::new();
        match &repo.backend {
            RepoStorageBackend::Sqlite { .. } => {
                let conn = ctx
                    .open_sqlite_capture_readonly(repo, "agent_session")
                    .await?;
                if let Ok(rows) = conn
                    .query_all_raw(Statement::from_sql_and_values(
                        conn.get_database_backend(),
                        "SELECT DISTINCT agent_kind FROM agent_session WHERE agent_kind IS NOT NULL AND agent_kind <> '' ORDER BY agent_kind ASC LIMIT ?",
                        [(MAX_CANDIDATES as i64).into()],
                    ))
                    .await
                {
                    for row in rows {
                        if let Ok(raw) = row.try_get_by_index::<String>(0) {
                            slugs.insert(normalize_agent_slug(&raw));
                        }
                    }
                }
                let _ = conn.close().await;
            }
            #[cfg(feature = "storage-redb")]
            RepoStorageBackend::Redb { .. } => {
                let store = ctx.open_redb_capture_store(repo).await?;
                let deadline = ctx.effective_provider_deadline();
                if let Ok(Some(agents)) =
                    store.list_distinct_session_agents_bounded_sync(MAX_CANDIDATES, deadline)
                {
                    for agent in agents {
                        slugs.insert(normalize_agent_slug(&agent));
                    }
                }
            }
        }
        Some(slugs.into_iter().collect())
    })
    .flatten()
    .unwrap_or_default()
}

/// Load trusted external RPC agent slugs from repository `config_kv` (`agent.trust.<slug>`),
/// filtering by `prefix` before applying the candidate cap on both SQLite and Redb.
fn load_trusted_rpc_slugs(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<String> {
    let mut slugs = BTreeSet::new();
    let trust_pfx = format!("agent.trust.{prefix}");
    match &repo.backend {
        RepoStorageBackend::Sqlite { db_path } => {
            let db_path = db_path.clone();
            let trust_pfx_owned = trust_pfx.clone();
            let trust_pfx_len = trust_pfx_owned.chars().count() as i64;
            let loaded = ctx
                .block_on_bounded(async move {
                    let mut out = BTreeSet::new();
                    let conn = ctx
                        .open_sqlite_readonly_checked(&db_path, DatabaseRole::Repository)
                        .await?;
                    if sqlite_has_table(&conn, "config_kv").await
                        && let Ok(rows) = conn
                            .query_all_raw(Statement::from_sql_and_values(
                                conn.get_database_backend(),
                                "SELECT DISTINCT key FROM config_kv \
                                 WHERE substr(key, 1, ?) = ? \
                                 ORDER BY key ASC LIMIT ?",
                                [
                                    trust_pfx_len.into(),
                                    trust_pfx_owned.into(),
                                    (MAX_CANDIDATES as i64).into(),
                                ],
                            ))
                            .await
                    {
                        for row in rows {
                            if let Ok(key) = row.try_get_by_index::<String>(0)
                                && let Some(slug) = key.strip_prefix("agent.trust.")
                                && !slug.is_empty()
                            {
                                out.insert(slug.to_string());
                            }
                        }
                    }
                    let _ = conn.close().await;
                    Some(out)
                })
                .flatten()
                .unwrap_or_default();
            slugs.extend(loaded);
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let Some(store) = ctx.open_redb_config_store(repo) else {
                return Vec::new();
            };
            let deadline = ctx.effective_provider_deadline();
            let _ = store.scan_distinct_keys_by_prefix_sync(&trust_pfx, deadline, |key| {
                if let Some(slug) = key.strip_prefix("agent.trust.")
                    && !slug.is_empty()
                {
                    slugs.insert(slug.to_string());
                    if slugs.len() >= MAX_CANDIDATES {
                        return std::ops::ControlFlow::Break(());
                    }
                }
                std::ops::ControlFlow::Continue(())
            });
        }
    }
    slugs.into_iter().collect()
}

/// Map a stored `agent_kind` (e.g. `claude_code`) to its canonical CLI slug (`claude-code`).
pub(crate) fn normalize_agent_slug(raw: &str) -> String {
    AgentKind::from_cli_slug(raw)
        .map(|kind| kind.as_cli_slug().to_string())
        .unwrap_or_else(|| raw.to_string())
}

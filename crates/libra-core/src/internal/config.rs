//! Config storage helpers backed by sea-orm.
//!
//! Two APIs exist side-by-side:
//!
//! 1. [`ConfigKv`] (preferred) — flat dotted keys like `remote.origin.url` stored
//!    in the `config_kv` table, with per-row encryption support and a richer
//!    set of CRUD primitives (`set`, `add`, `unset`, `unset_all`, regex/prefix
//!    queries). All new code should use this API.
//! 2. [`Config`] (deprecated) — three-column form `(configuration, name, key)`
//!    stored in the legacy `config` table. Retained for backwards-compatible
//!    repos that have not yet migrated.
//!
//! Both APIs follow the same `*_with_conn` transaction-safety convention used
//! by [`crate::internal::branch`]: callers inside an open transaction must use
//! the `_with_conn` variants to avoid acquiring a second pool connection
//! (which deadlocks under SQLite's writer-serialisation).
//!
//! Cross-cutting helpers in this module:
//! - [`resolve_env`] / [`resolve_env_for_target`]: cascading env-var resolution
//!   (process env > local repo config > global config).
//! - [`is_sensitive_key`] / [`is_vault_internal_key`]: heuristics that drive the
//!   encrypt-by-default policy in `libra config`.
//! - [`encrypt_value`] / [`decrypt_value`]: thin wrappers over the vault module.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, anyhow};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction,
    EntityTrait, ModelTrait, QueryFilter, QueryOrder, entity::ActiveModelTrait,
    sea_query::LikeExpr,
};

use crate::{
    internal::{
        db::{DatabaseRole, get_db_conn_instance, get_db_conn_instance_for_path, schema},
        head::Head,
        model::{
            config::{self, ActiveModel, Model},
            config_kv,
        },
        vault::{decrypt_token, encrypt_token, load_unseal_key_for_scope},
    },
    utils::util::{DATABASE, ROOT_DIR, try_get_storage_path},
};

pub(crate) mod global_migration;

// ─────────────────────────────────────────────────────────────────────────────
// ConfigKv — new flat key/value API backed by the `config_kv` table
// ─────────────────────────────────────────────────────────────────────────────

/// Internal wire/storage sentinel representing a Git valueless (implicit-NULL)
/// configuration entry (`[section] key` or `-c section.key` without `=`).
///
/// Git config values are NUL-terminated C strings and can never contain a NUL
/// byte (`\0`). Encoding valueless entries with this sentinel lets SQLite
/// `config_kv`, Redb `CONFIG_KV_TABLE` (codec v1), `ConfigStore`, `ScopedConfig`,
/// and bidirectional SQLite<->Redb migration round-trip valueless keys
/// losslessly without altering database schema version ledgers or breaking
/// existing `ConfigKvEntry` / `ConfigEntry` struct literals.
pub const VALUELESS_CONFIG_SENTINEL: &str = "\0__libra_valueless__";

/// Return `true` when `raw` is the internal storage sentinel for a valueless
/// (implicit-NULL) configuration entry.
#[inline]
pub fn is_valueless_config_raw(raw: &str) -> bool {
    raw == VALUELESS_CONFIG_SENTINEL
}

/// One row from the `config_kv` table, decoded for application use.
///
/// `encrypted == true` means `value` is hex-encoded ciphertext that must be
/// decrypted via [`decrypt_value`] before display. The encrypt flag is stored
/// as INTEGER (0/1) in SQLite; this struct normalises it to `bool`.
///
/// A valueless (implicit-NULL) entry is encoded with `encrypted == false` and
/// `value == VALUELESS_CONFIG_SENTINEL`; inspect it with [`Self::is_valueless`]
/// or [`Self::effective_value`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigKvEntry {
    /// Dotted config key, e.g. `remote.origin.url` or `vault.env.GEMINI_API_KEY`.
    pub key: String,
    /// Either plaintext, hex ciphertext (when `encrypted`), or
    /// [`VALUELESS_CONFIG_SENTINEL`] for a valueless key.
    pub value: String,
    /// `true` when `value` is hex-encoded ciphertext.
    pub encrypted: bool,
}

impl ConfigKvEntry {
    /// Construct a valueless (implicit-NULL) configuration entry for `key`.
    pub fn valueless(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: VALUELESS_CONFIG_SENTINEL.to_string(),
            encrypted: false,
        }
    }

    /// Return `true` when this entry represents a valueless (implicit-NULL) key.
    #[inline]
    pub fn is_valueless(&self) -> bool {
        !self.encrypted && is_valueless_config_raw(&self.value)
    }

    /// Return `None` for a valueless key and `Some(&self.value)` otherwise.
    #[inline]
    pub fn effective_value(&self) -> Option<&str> {
        if self.is_valueless() {
            None
        } else {
            Some(self.value.as_str())
        }
    }

    /// Convert a sea-orm row into the public [`ConfigKvEntry`] shape.
    fn from_model(m: &config_kv::Model) -> Self {
        Self {
            key: m.key.clone(),
            value: m.value.clone(),
            encrypted: m.encrypted != 0,
        }
    }
}

pub const PLAINTEXT_ENCRYPTED_REPLACEMENT: &str =
    "cannot replace an encrypted configuration value with plaintext";

/// Physical replacement rows; exact singleton updates preserve its identity.
pub(crate) struct ConfigSetReplacement {
    exact: bool,
    rows: Vec<config_kv::Model>,
}

impl ConfigSetReplacement {
    pub(crate) fn entries(&self) -> Vec<ConfigKvEntry> {
        self.rows.iter().map(ConfigKvEntry::from_model).collect()
    }

    fn has_encrypted(&self) -> bool {
        self.rows.iter().any(|row| row.encrypted != 0)
    }
}

fn remote_namespace_variable<'a>(key: &'a str, remote: &str) -> Option<&'a str> {
    let (name, variable) = key.strip_prefix("remote.")?.rsplit_once('.')?;
    (name == remote).then_some(variable)
}

fn ssh_remote_namespace_variable<'a>(key: &'a str, remote: &str) -> Option<&'a str> {
    let (name, variable) = key.strip_prefix("vault.ssh.")?.rsplit_once('.')?;
    (name == remote).then_some(variable)
}

fn rewrite_fetch_refspec_destination(value: &str, old: &str, new: &str) -> String {
    let Some((source, destination)) = value.split_once(':') else {
        return value.to_string();
    };
    let old_prefix = format!("refs/remotes/{old}/");
    let Some(suffix) = destination.strip_prefix(&old_prefix) else {
        return value.to_string();
    };
    format!("{source}:refs/remotes/{new}/{suffix}")
}

/// Flat key/value configuration access backed by the `config_kv` table.
///
/// Marker struct; all methods are associated functions. Calling a method
/// without `_with_conn` acquires its own connection — do **not** call those
/// from inside a `db.transaction(|txn| { ... })` block (deadlock).
/// Parse Git's boolean config spellings (`git_parse_maybe_bool_text`):
/// `true`/`yes`/`on`/`1` → `Some(true)`, `false`/`no`/`off`/`0` →
/// `Some(false)` (trimmed, case-insensitive), anything else → `None`.
/// SHARED by every `core.bare` reader so a valid non-literal spelling can
/// never classify differently across commands.
pub fn parse_git_bool(value: &str) -> Option<bool> {
    if is_valueless_config_raw(value) {
        return Some(true);
    }
    match value.trim() {
        v if v.eq_ignore_ascii_case("true")
            || v.eq_ignore_ascii_case("yes")
            || v.eq_ignore_ascii_case("on")
            || v == "1" =>
        {
            Some(true)
        }
        v if v.eq_ignore_ascii_case("false")
            || v.eq_ignore_ascii_case("no")
            || v.eq_ignore_ascii_case("off")
            || v == "0" =>
        {
            Some(false)
        }
        _ => None,
    }
}

pub struct ConfigKv;

impl ConfigKv {
    // ── Core CRUD (_with_conn) ───────────────────────────────────────────

    /// Get the last value for a key (last-one-wins for multi-value keys).
    ///
    /// Boundary conditions:
    /// - Returns `Ok(None)` if no row exists.
    /// - When multiple rows share the key (multi-value config like
    ///   `remote.origin.fetch`), the row with the highest `id` wins,
    ///   matching git's "last write" rule.
    /// - The returned value is *not* decrypted; callers must inspect
    ///   `encrypted` and call [`decrypt_value`] themselves.
    pub async fn get_with_conn<C: ConnectionTrait>(
        db: &C,
        key: &str,
    ) -> Result<Option<ConfigKvEntry>> {
        let row = config_kv::Entity::find()
            .filter(config_kv::Column::Key.eq(key))
            .order_by_desc(config_kv::Column::Id)
            .one(db)
            .await
            .context("failed to query config_kv")?;
        Ok(row.as_ref().map(ConfigKvEntry::from_model))
    }

    /// Get all values for a key (preserves insertion order via ascending `id`).
    ///
    /// Used by multi-value keys (e.g. `remote.origin.fetch` may have several
    /// refspec entries). Returns an empty `Vec` when no rows match.
    pub async fn get_all_with_conn<C: ConnectionTrait>(
        db: &C,
        key: &str,
    ) -> Result<Vec<ConfigKvEntry>> {
        let rows = config_kv::Entity::find()
            .filter(config_kv::Column::Key.eq(key))
            .order_by_asc(config_kv::Column::Id)
            .all(db)
            .await
            .context("failed to query config_kv")?;
        Ok(rows.iter().map(ConfigKvEntry::from_model).collect())
    }

    /// Get every value for a config variable while matching only the variable
    /// name case-insensitively. The section/subsection prefix remains
    /// case-sensitive, matching Git's config rules, and insertion order is
    /// preserved for multi-valued variables such as `remote.<name>.fetch`.
    pub async fn get_var_all_case_insensitive_with_conn<C: ConnectionTrait>(
        db: &C,
        prefix: &str,
        variable: &str,
    ) -> Result<Vec<ConfigKvEntry>> {
        let rows = config_kv::Entity::find()
            .filter(config_kv::Column::Key.starts_with(prefix))
            .order_by_asc(config_kv::Column::Id)
            .all(db)
            .await
            .context("failed to query case-insensitive multi-value config variable")?;
        Ok(rows
            .iter()
            .filter(|row| {
                row.key
                    .strip_prefix(prefix)
                    .is_some_and(|name| name.eq_ignore_ascii_case(variable))
            })
            .map(ConfigKvEntry::from_model)
            .collect())
    }

    /// Count values for a key.
    ///
    /// Returns `Ok(0)` when no rows exist. Used by callers that need to decide
    /// between `set` (single-value) and `add` (multi-value) semantics.
    pub async fn count_values_with_conn<C: ConnectionTrait>(db: &C, key: &str) -> Result<usize> {
        let rows = config_kv::Entity::find()
            .filter(config_kv::Column::Key.eq(key))
            .all(db)
            .await
            .context("failed to count config_kv entries")?;
        Ok(rows.len())
    }

    /// Set a config value (upsert).
    ///
    /// Functional scope:
    /// - If exactly one row exists for `key`, updates it in place.
    /// - If no row exists, inserts a fresh row.
    /// - When the existing row is encrypted but `encrypted == false` is
    ///   passed, the encryption flag is *inherited* (preserved). This avoids
    ///   accidentally downgrading a sensitive value to plaintext.
    ///
    /// Boundary conditions:
    /// - Returns `Err` if multiple rows already exist for `key` — the caller
    ///   must explicitly `unset_all` first or use `add`. Mirrors `git config`'s
    ///   exit code 5.
    pub async fn set_with_conn<C: ConnectionTrait>(
        db: &C,
        key: &str,
        value: &str,
        encrypted: bool,
    ) -> Result<()> {
        let replacement = Self::select_set_replacement_with_conn(db, key).await?;
        Self::write_set_replacement_with_conn(db, key, value, encrypted, replacement).await
    }

    /// Select exactly the records a single-value assignment will replace.
    /// Reads and `add` deliberately retain their own exact-match semantics.
    pub(crate) async fn select_set_replacement_with_conn<C: ConnectionTrait>(
        db: &C,
        key: &str,
    ) -> Result<ConfigSetReplacement> {
        // Exact-case matches first: a genuinely multi-valued key (built with
        // `add`) refuses `set`, as before.
        let exact = config_kv::Entity::find()
            .filter(config_kv::Column::Key.eq(key))
            .all(db)
            .await
            .context("failed to query config_kv for set")?;
        if exact.len() > 1 {
            return Err(anyhow!(
                "cannot set '{}': {} values exist for this key (use `unset-all` to clear)",
                key,
                exact.len()
            ));
        }
        if !exact.is_empty() {
            return Ok(ConfigSetReplacement {
                exact: true,
                rows: exact,
            });
        }
        // No exact-case row: Git config variable names are case-insensitive, so
        // `set` to a different casing of the same logical key must replace the
        // other-cased row(s) (e.g. a default `remote.<n>.fetch` written by
        // `remote add` is superseded by `config set remote.<n>.Fetch`). SQLite
        // `LIKE` matches ASCII case-insensitively. Escape its pattern characters
        // so `%`, `_`, and the escape character itself remain literal key bytes.
        let literal_key = key
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let other_cased = config_kv::Entity::find()
            .filter(config_kv::Column::Key.like(LikeExpr::new(literal_key).escape('\\')))
            .all(db)
            .await
            .context("failed to query config_kv for case-insensitive set")?;
        Ok(ConfigSetReplacement {
            exact: false,
            rows: other_cased,
        })
    }

    /// Recheck prepared ciphertext under the caller's existing SQLite writer lock.
    /// The caller owns rollback, including its configuration compatibility barrier.
    pub(crate) async fn set_prepared_with_conn(
        db: &DatabaseTransaction,
        key: &str,
        value: &str,
        encrypted: bool,
    ) -> Result<()> {
        let replacement = Self::select_set_replacement_with_conn(db, key).await?;
        if !encrypted && replacement.has_encrypted() {
            return Err(anyhow!(PLAINTEXT_ENCRYPTED_REPLACEMENT));
        }
        Self::write_set_replacement_with_conn(db, key, value, encrypted, replacement).await
    }

    async fn write_set_replacement_with_conn<C: ConnectionTrait>(
        db: &C,
        key: &str,
        value: &str,
        encrypted: bool,
        replacement: ConfigSetReplacement,
    ) -> Result<()> {
        // The raw storage API retains its historical flag-inheritance contract.
        let effective_encrypted = encrypted || replacement.has_encrypted();
        if replacement.exact {
            let row = replacement.rows.into_iter().next().ok_or_else(|| {
                anyhow!("exact configuration replacement is missing its selected row")
            })?;
            let mut active: config_kv::ActiveModel = row.into();
            active.value = Set(value.to_owned());
            active.encrypted = Set(if effective_encrypted { 1 } else { 0 });
            active
                .update(db)
                .await
                .context("failed to update config_kv")?;
            return Ok(());
        }
        for row in replacement.rows {
            row.delete(db)
                .await
                .context("failed to remove other-cased config_kv row")?;
        }
        let entry = config_kv::ActiveModel {
            key: Set(key.to_owned()),
            value: Set(value.to_owned()),
            encrypted: Set(if effective_encrypted { 1 } else { 0 }),
            ..Default::default()
        };
        entry.save(db).await.context("failed to insert config_kv")?;
        Ok(())
    }

    /// Add a value for a key (allows duplicates, for multi-value keys).
    ///
    /// Enforces same-key-same-state: if existing entries for this key have a
    /// different encryption state, the insert is rejected. If existing entries
    /// are encrypted and `encrypted` is false, the encryption state is
    /// inherited (auto-promoted to encrypted).
    ///
    /// Boundary conditions:
    /// - First-write (no rows yet) is always accepted with the requested flag.
    /// - Returns `Err` when mixing plaintext and encrypted values would result.
    ///   This is a hard invariant of `config_kv`; callers cannot opt out.
    pub async fn add_with_conn<C: ConnectionTrait>(
        db: &C,
        key: &str,
        value: &str,
        encrypted: bool,
    ) -> Result<()> {
        // Check existing entries for encryption state inheritance / conflict
        let existing = config_kv::Entity::find()
            .filter(config_kv::Column::Key.eq(key))
            .all(db)
            .await
            .context("failed to query config_kv for add")?;

        let has_encrypted = existing.iter().any(|e| e.encrypted != 0);
        let has_plaintext = existing.iter().any(|e| e.encrypted == 0);

        // Inherit encryption from existing entries
        let effective_encrypted = encrypted || has_encrypted;

        // Reject mixed encryption states
        if !existing.is_empty()
            && ((effective_encrypted && has_plaintext) || (!effective_encrypted && has_encrypted))
        {
            return Err(anyhow!(
                "cannot mix encrypted and plaintext values for the same key"
            ));
        }

        let entry = config_kv::ActiveModel {
            key: Set(key.to_owned()),
            value: Set(value.to_owned()),
            encrypted: Set(if effective_encrypted { 1 } else { 0 }),
            ..Default::default()
        };
        entry
            .save(db)
            .await
            .context("failed to add config_kv entry")?;
        Ok(())
    }

    /// Delete the first matching entry for a key.
    /// Returns the number of rows deleted (0 or 1).
    ///
    /// Boundary conditions: returns `Err` if multiple rows match — caller must
    /// use [`Self::unset_all_with_conn`] explicitly to remove every row.
    pub async fn unset_with_conn<C: ConnectionTrait>(db: &C, key: &str) -> Result<usize> {
        let rows = config_kv::Entity::find()
            .filter(config_kv::Column::Key.eq(key))
            .all(db)
            .await
            .context("failed to query config_kv for unset")?;

        if rows.len() > 1 {
            return Err(anyhow!(
                "cannot unset '{}': {} values exist for this key",
                key,
                rows.len()
            ));
        }

        if let Some(row) = rows.into_iter().next() {
            row.delete(db)
                .await
                .context("failed to delete config_kv entry")?;
            Ok(1)
        } else {
            Ok(0)
        }
    }

    /// Delete only the entries whose value matches `matcher` (Git's
    /// `--unset <key> <value-pattern>`). Returns the removed count.
    pub async fn unset_matching_with_conn<C: ConnectionTrait>(
        db: &C,
        key: &str,
        matcher: impl Fn(&str) -> bool,
    ) -> Result<usize> {
        let rows = config_kv::Entity::find()
            .filter(config_kv::Column::Key.eq(key))
            .all(db)
            .await
            .context("failed to query config_kv for unset")?;

        let mut removed = 0usize;
        for row in rows {
            if !matcher(&row.value) {
                continue;
            }
            row.delete(db)
                .await
                .context("failed to delete config_kv entry")?;
            removed += 1;
        }
        Ok(removed)
    }

    /// Delete all matching entries for a key.
    /// Returns the number of rows deleted (0 if none matched).
    pub async fn unset_all_with_conn<C: ConnectionTrait>(db: &C, key: &str) -> Result<usize> {
        let rows = config_kv::Entity::find()
            .filter(config_kv::Column::Key.eq(key))
            .all(db)
            .await
            .context("failed to query config_kv for unset_all")?;

        let count = rows.len();
        for row in rows {
            row.delete(db)
                .await
                .context("failed to delete config_kv entry")?;
        }
        Ok(count)
    }

    /// List all config entries in insertion order.
    ///
    /// Useful for `libra config --list`. Encrypted values are returned as
    /// hex ciphertext; the CLI is responsible for redaction.
    pub async fn list_all_with_conn<C: ConnectionTrait>(db: &C) -> Result<Vec<ConfigKvEntry>> {
        let rows = config_kv::Entity::find()
            .order_by_asc(config_kv::Column::Id)
            .all(db)
            .await
            .context("failed to list config_kv")?;
        Ok(rows.iter().map(ConfigKvEntry::from_model).collect())
    }

    /// Get all entries whose key starts with the given prefix.
    ///
    /// Used by domain helpers (`all_remote_configs`, etc.) to scope searches
    /// without having to enumerate every section name. Empty prefix returns
    /// all rows in key order.
    pub async fn get_by_prefix_with_conn<C: ConnectionTrait>(
        db: &C,
        prefix: &str,
    ) -> Result<Vec<ConfigKvEntry>> {
        let rows = config_kv::Entity::find()
            .filter(config_kv::Column::Key.starts_with(prefix))
            .order_by_asc(config_kv::Column::Key)
            // Stable tie-breaker so multi-value keys keep insertion order — e.g.
            // `--rename-section` must preserve the order of duplicate values.
            .order_by_asc(config_kv::Column::Id)
            .all(db)
            .await
            .context("failed to query config_kv by prefix")?;
        Ok(rows.iter().map(ConfigKvEntry::from_model).collect())
    }

    /// Resolve a config variable whose **name** is matched case-insensitively,
    /// matching Git semantics (config variable names are case-insensitive; the
    /// subsection between dots is *not*). `prefix` is the case-sensitive
    /// `section[.subsection].` part (including the trailing dot) and `variable`
    /// is the variable name in any case; among rows whose key equals
    /// `<prefix><variable>` (variable compared ASCII-case-insensitively) the
    /// highest-`id` (most recently inserted) match is returned.
    ///
    /// In normal use a logical variable has exactly **one** row — `set` updates
    /// it in place — so the case folding is what matters: a value written under
    /// either the camelCase spelling (`pushRemote`) or the lowercase form
    /// emitted by `git config --list` / imports (`pushremote`) resolves to that
    /// single value. The only case the `id` ordering disambiguates is the config
    /// *anomaly* where two distinct case-variant rows coexist (Libra stores keys
    /// case-sensitively, so this is possible when a variable is written under two
    /// different spellings, but never when one spelling is used consistently or
    /// via Git imports); there the result is deterministic (most recently inserted
    /// spelling) but not a true cross-spelling last-write, which the `config_kv`
    /// schema (no write-order column) cannot represent.
    pub async fn get_var_case_insensitive_with_conn<C: ConnectionTrait>(
        db: &C,
        prefix: &str,
        variable: &str,
    ) -> Result<Option<ConfigKvEntry>> {
        let rows = config_kv::Entity::find()
            .filter(config_kv::Column::Key.starts_with(prefix))
            // Newest first so the first case-insensitive match is the most
            // recently inserted variant (see doc note on the anomaly case).
            .order_by_desc(config_kv::Column::Id)
            .all(db)
            .await
            .context("failed to query config_kv for case-insensitive variable")?;
        Ok(rows
            .iter()
            .find(|row| {
                row.key
                    .strip_prefix(prefix)
                    .map(|var| var.eq_ignore_ascii_case(variable))
                    .unwrap_or(false)
            })
            .map(ConfigKvEntry::from_model))
    }

    /// Get all entries whose key matches a regex pattern.
    ///
    /// Boundary conditions:
    /// - Returns `Err` for invalid regex syntax.
    /// - SQLite has no native `REGEXP`, so we fetch every row and filter in
    ///   Rust. Acceptable cost given config tables are small.
    pub async fn get_regexp_with_conn<C: ConnectionTrait>(
        db: &C,
        pattern: &str,
    ) -> Result<Vec<ConfigKvEntry>> {
        // SQLite doesn't have native regex, so we fetch all and filter in Rust.
        let re = regex::Regex::new(pattern)
            .map_err(|e| anyhow!("invalid regex pattern '{}': {}", pattern, e))?;
        let rows = config_kv::Entity::find()
            .order_by_asc(config_kv::Column::Id)
            .all(db)
            .await
            .context("failed to query config_kv for regexp")?;
        Ok(rows
            .iter()
            .filter(|r| re.is_match(&r.key))
            .map(ConfigKvEntry::from_model)
            .collect())
    }

    // ── Convenience wrappers (acquire DB conn from pool) ─────────────────
    // Each of these pairs with a `*_with_conn` variant above. They acquire
    // a connection from the global pool; do not call them inside a
    // `db.transaction(|txn| { ... })` block — that deadlocks. Use the
    // `_with_conn` variant instead.

    pub async fn get_with_store(
        store: &dyn crate::storage::ConfigStore,
        key: &str,
    ) -> Result<Option<ConfigKvEntry>> {
        let entry = store
            .get(key)
            .await
            .map_err(|err| anyhow!("failed to query config_kv from store: {err}"))?;
        Ok(entry.map(|e| ConfigKvEntry {
            key: e.key,
            value: e.value,
            encrypted: e.encrypted,
        }))
    }

    pub async fn get_all_with_store(
        store: &dyn crate::storage::ConfigStore,
        key: &str,
    ) -> Result<Vec<ConfigKvEntry>> {
        let rows = store
            .get_all(key)
            .await
            .map_err(|err| anyhow!("failed to query config_kv from store: {err}"))?;
        Ok(rows
            .into_iter()
            .map(|e| ConfigKvEntry {
                key: e.key,
                value: e.value,
                encrypted: e.encrypted,
            })
            .collect())
    }

    pub async fn set_with_store(
        store: &dyn crate::storage::ConfigStore,
        key: &str,
        value: &str,
        encrypted: bool,
    ) -> Result<()> {
        store
            .set(key, value, encrypted)
            .await
            .map_err(|err| anyhow!("failed to set config_kv in store: {err}"))
    }

    /// Store a valueless (implicit-NULL) configuration entry in `store`.
    pub async fn set_valueless_with_store(
        store: &dyn crate::storage::ConfigStore,
        key: &str,
    ) -> Result<()> {
        Self::set_with_store(store, key, VALUELESS_CONFIG_SENTINEL, false).await
    }

    pub async fn add_with_store(
        store: &dyn crate::storage::ConfigStore,
        key: &str,
        value: &str,
        encrypted: bool,
    ) -> Result<()> {
        store
            .add(key, value, encrypted)
            .await
            .map_err(|err| anyhow!("failed to add config_kv in store: {err}"))
    }

    /// Append a valueless (implicit-NULL) configuration entry in `store`.
    pub async fn add_valueless_with_store(
        store: &dyn crate::storage::ConfigStore,
        key: &str,
    ) -> Result<()> {
        Self::add_with_store(store, key, VALUELESS_CONFIG_SENTINEL, false).await
    }

    pub async fn unset_with_store(
        store: &dyn crate::storage::ConfigStore,
        key: &str,
    ) -> Result<usize> {
        store
            .unset(key)
            .await
            .map_err(|err| anyhow!("failed to unset config_kv in store: {err}"))
    }

    pub async fn unset_all_with_store(
        store: &dyn crate::storage::ConfigStore,
        key: &str,
    ) -> Result<usize> {
        store
            .unset_all(key)
            .await
            .map_err(|err| anyhow!("failed to unset_all config_kv in store: {err}"))
    }

    pub async fn list_all_with_store(
        store: &dyn crate::storage::ConfigStore,
    ) -> Result<Vec<ConfigKvEntry>> {
        let rows = store
            .list_all()
            .await
            .map_err(|err| anyhow!("failed to list config_kv from store: {err}"))?;
        Ok(rows
            .into_iter()
            .map(|e| ConfigKvEntry {
                key: e.key,
                value: e.value,
                encrypted: e.encrypted,
            })
            .collect())
    }

    pub async fn get_by_prefix_with_store(
        store: &dyn crate::storage::ConfigStore,
        prefix: &str,
    ) -> Result<Vec<ConfigKvEntry>> {
        let rows = store
            .get_by_prefix(prefix)
            .await
            .map_err(|err| anyhow!("failed to query config_kv by prefix from store: {err}"))?;
        Ok(rows
            .into_iter()
            .map(|e| ConfigKvEntry {
                key: e.key,
                value: e.value,
                encrypted: e.encrypted,
            })
            .collect())
    }

    /// Read a key from an external configuration scope (`GlobalConfig` or
    /// `SystemConfig`) obeying `ADR-RB-02` #2 (checks `config-format.json` first,
    /// dispatches by `runtime_backend`, fails closed on unmigrated/missing scope
    /// under pure-redb instead of silently returning empty config).
    pub async fn get_in_config_scope(
        scope_dir: &Path,
        role: DatabaseRole,
        runtime_backend: crate::storage::StorageBackendKind,
        key: &str,
    ) -> crate::storage::StorageResult<Option<ConfigKvEntry>> {
        let store =
            crate::storage::open_config_scope_for_read(scope_dir, role, runtime_backend).await?;
        let entry = store.get(key).await?;
        Ok(entry.map(|e| ConfigKvEntry {
            key: e.key,
            value: e.value,
            encrypted: e.encrypted,
        }))
    }

    /// Pool-acquiring counterpart of [`Self::get_with_conn`].
    pub async fn get(key: &str) -> Result<Option<ConfigKvEntry>> {
        if let Some(entry) =
            current_cli_config_override_last_expanded(LocalIdentityTarget::CurrentRepo, key).await?
        {
            return Ok(Some(entry.to_config_kv_entry()));
        }
        record_persistent_config_open();
        match crate::storage::runtime::detect_current_repo_backend().map_err(|err| anyhow!(err))? {
            crate::storage::StorageBackendKind::Sqlite => {
                let storage_dir = try_get_storage_path(None)
                    .map_err(|err| anyhow!("not inside a libra repository: {err}"))?;
                let db_path = storage_dir.join(DATABASE);
                let db = get_db_conn_instance_for_path(&db_path)
                    .await
                    .map_err(|err| {
                        anyhow!(
                            "failed to open repository database {}: {err}",
                            db_path.display()
                        )
                    })?;
                Self::get_with_conn(&db, key).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_only()
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::get_with_store(store.as_ref(), key).await
            }
        }
    }

    /// Non-panicking counterpart of [`Self::get`].
    pub async fn get_best_effort(key: &str) -> Result<Option<ConfigKvEntry>> {
        if let Some(entry) =
            current_cli_config_override_last_expanded(LocalIdentityTarget::CurrentRepo, key).await?
        {
            return Ok(Some(entry.to_config_kv_entry()));
        }
        record_persistent_config_open();
        let storage_dir = try_get_storage_path(None)
            .map_err(|err| anyhow!("not inside a libra repository: {err}"))?;
        match crate::storage::runtime::detect_repo_backend(&storage_dir)
            .map_err(|err| anyhow!(err))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db_path = storage_dir.join(DATABASE);
                let db = get_db_conn_instance_for_path(&db_path)
                    .await
                    .map_err(|err| {
                        anyhow!(
                            "failed to open repository database {}: {err}",
                            db_path.display()
                        )
                    })?;
                Self::get_with_conn(&db, key).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_repo_config_store_read_only(&storage_dir)
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::get_with_store(store.as_ref(), key).await
            }
        }
    }

    /// Pool-acquiring counterpart of [`Self::get_all_with_conn`].
    pub async fn get_all(key: &str) -> Result<Vec<ConfigKvEntry>> {
        let mut entries = match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| anyhow!(err))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::get_all_with_conn(&db, key).await?
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_only()
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::get_all_with_store(store.as_ref(), key).await?
            }
        };
        for entry in current_cli_config_override_all(key) {
            entries.push(entry.to_config_kv_entry());
        }
        Ok(entries)
    }

    /// Pool-acquiring counterpart of
    /// [`Self::get_var_all_case_insensitive_with_conn`].
    pub async fn get_var_all_case_insensitive(
        prefix: &str,
        variable: &str,
    ) -> Result<Vec<ConfigKvEntry>> {
        let mut entries = match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| anyhow!(err))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::get_var_all_case_insensitive_with_conn(&db, prefix, variable).await?
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_only()
                    .await
                    .map_err(|err| anyhow!(err))?;
                let rows = Self::list_all_with_store(store.as_ref()).await?;
                rows.into_iter()
                    .filter(|row| {
                        row.key
                            .strip_prefix(prefix)
                            .is_some_and(|name| name.eq_ignore_ascii_case(variable))
                    })
                    .collect()
            }
        };
        let requested = format!("{prefix}{variable}");
        for entry in current_cli_config_override_all(&requested) {
            entries.push(entry.to_config_kv_entry());
        }
        Ok(entries)
    }

    /// Pool-acquiring counterpart of [`Self::set_with_conn`].
    pub async fn set(key: &str, value: &str, encrypted: bool) -> Result<()> {
        match crate::storage::runtime::detect_current_repo_backend().map_err(|err| anyhow!(err))? {
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::set_with_conn(&db, key, value, encrypted).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::set_with_store(store.as_ref(), key, value, encrypted).await
            }
        }
    }

    /// Atomically apply a sequence of configuration mutations inside one
    /// repository storage transaction, returning each operation's applied flag
    /// and pre-mutation snapshot.
    pub async fn apply_batch(
        ops: &[crate::storage::ConfigBatchOp],
    ) -> Result<Vec<crate::storage::ConfigBatchAppliedOp>> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        match crate::storage::runtime::detect_current_repo_backend().map_err(|err| anyhow!(err))? {
            crate::storage::StorageBackendKind::Sqlite => {
                #[cfg(feature = "storage-sqlite")]
                {
                    let db = get_db_conn_instance().await;
                    let store = crate::storage::sqlite::SqliteConfigStore::from_connection(
                        db,
                        crate::internal::db::schema::DatabaseRole::Repository,
                        false,
                    )
                    .map_err(|err| anyhow!(err))?;
                    crate::storage::ConfigStore::apply_batch(&store, ops)
                        .await
                        .map_err(|err| anyhow!("failed to apply config_kv batch in store: {err}"))
                }
                #[cfg(not(feature = "storage-sqlite"))]
                {
                    let _ = ops;
                    Err(anyhow!("SQLite storage backend is disabled in this build"))
                }
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                    .await
                    .map_err(|err| anyhow!(err))?;
                store
                    .apply_batch(ops)
                    .await
                    .map_err(|err| anyhow!("failed to apply config_kv batch in store: {err}"))
            }
        }
    }

    /// Store a valueless (implicit-NULL) entry on `db`.
    pub async fn set_valueless_with_conn<C: ConnectionTrait>(db: &C, key: &str) -> Result<()> {
        Self::set_with_conn(db, key, VALUELESS_CONFIG_SENTINEL, false).await
    }

    /// Append a valueless (implicit-NULL) entry on `db`.
    pub async fn add_valueless_with_conn<C: ConnectionTrait>(db: &C, key: &str) -> Result<()> {
        Self::add_with_conn(db, key, VALUELESS_CONFIG_SENTINEL, false).await
    }

    /// Store a valueless (implicit-NULL) entry in the current repository.
    pub async fn set_valueless(key: &str) -> Result<()> {
        Self::set(key, VALUELESS_CONFIG_SENTINEL, false).await
    }

    /// Append a valueless (implicit-NULL) entry in the current repository.
    pub async fn add_valueless(key: &str) -> Result<()> {
        Self::add(key, VALUELESS_CONFIG_SENTINEL, false).await
    }

    /// Pool-acquiring counterpart of [`Self::add_with_conn`].
    pub async fn add(key: &str, value: &str, encrypted: bool) -> Result<()> {
        match crate::storage::runtime::detect_current_repo_backend().map_err(|err| anyhow!(err))? {
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::add_with_conn(&db, key, value, encrypted).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::add_with_store(store.as_ref(), key, value, encrypted).await
            }
        }
    }

    /// Pool-acquiring counterpart of [`Self::unset_with_conn`].
    pub async fn unset(key: &str) -> Result<usize> {
        match crate::storage::runtime::detect_current_repo_backend().map_err(|err| anyhow!(err))? {
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::unset_with_conn(&db, key).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::unset_with_store(store.as_ref(), key).await
            }
        }
    }

    /// Pool-acquiring counterpart of [`Self::unset_all_with_conn`].
    pub async fn unset_all(key: &str) -> Result<usize> {
        match crate::storage::runtime::detect_current_repo_backend().map_err(|err| anyhow!(err))? {
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::unset_all_with_conn(&db, key).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::unset_all_with_store(store.as_ref(), key).await
            }
        }
    }

    /// List persisted repository `config_kv` entries in insertion order
    /// without injecting command-line `-c` overrides.
    pub async fn list_persisted_local() -> Result<Vec<ConfigKvEntry>> {
        match crate::storage::runtime::detect_current_repo_backend().map_err(|err| anyhow!(err))? {
            crate::storage::StorageBackendKind::Sqlite => {
                let db = crate::internal::worktree_scope::request_db()
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::list_all_with_conn(&db).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_only()
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::list_all_with_store(store.as_ref()).await
            }
        }
    }

    /// Pool-acquiring counterpart of [`Self::list_all_with_conn`].
    pub async fn list_all() -> Result<Vec<ConfigKvEntry>> {
        let mut entries = Self::list_persisted_local().await?;
        append_cli_config_overrides(&mut entries, None);
        Ok(entries)
    }

    /// Pool-acquiring counterpart of [`Self::get_by_prefix_with_conn`].
    pub async fn get_by_prefix(prefix: &str) -> Result<Vec<ConfigKvEntry>> {
        let mut entries = match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|err| anyhow!(err))?
        {
            crate::storage::StorageBackendKind::Sqlite => {
                let db = crate::internal::worktree_scope::request_db()
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::get_by_prefix_with_conn(&db, prefix).await?
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_only()
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::get_by_prefix_with_store(store.as_ref(), prefix).await?
            }
        };
        append_cli_config_overrides(&mut entries, Some(prefix));
        Ok(entries)
    }

    /// Storage-trait counterpart of [`Self::get_var_case_insensitive_with_conn`].
    ///
    /// Uses [`crate::storage::config_store::ConfigStore::list_all`] — which returns rows ordered by ascending
    /// primary row `id` on both SQLite (`ORDER BY id ASC`) and Redb
    /// (`CONFIG_KV_TABLE` `u64` primary key) — and scans in reverse so coexisting
    /// case-variant keys always select the highest-`id` (most recently inserted)
    /// row identically to [`Self::get_var_case_insensitive_with_conn`].
    pub async fn get_var_case_insensitive_with_store(
        store: &dyn crate::storage::config_store::ConfigStore,
        prefix: &str,
        variable: &str,
    ) -> Result<Option<ConfigKvEntry>> {
        let rows = store.list_all().await.map_err(|err| {
            anyhow!("failed to query config_kv for case-insensitive variable: {err}")
        })?;
        let needle = variable.to_ascii_lowercase();
        Ok(rows.into_iter().rev().find_map(|entry| {
            entry
                .key
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.to_ascii_lowercase() == needle)
                .then_some(ConfigKvEntry {
                    key: entry.key,
                    value: entry.value,
                    encrypted: entry.encrypted,
                })
        }))
    }

    /// Pool-acquiring counterpart of [`Self::get_var_case_insensitive_with_conn`].
    pub async fn get_var_case_insensitive(
        prefix: &str,
        variable: &str,
    ) -> Result<Option<ConfigKvEntry>> {
        let requested = format!("{prefix}{variable}");
        if let Some(entry) = current_cli_config_override_last(&requested) {
            return Ok(Some(entry.to_config_kv_entry()));
        }
        match crate::storage::runtime::detect_current_repo_backend().map_err(|err| anyhow!(err))? {
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::get_var_case_insensitive_with_conn(&db, prefix, variable).await
            }
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_only()
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::get_var_case_insensitive_with_store(store.as_ref(), prefix, variable).await
            }
        }
    }

    // ── Type helpers ─────────────────────────────────────────────────────

    /// Storage-trait counterpart of [`Self::get_bool_with_conn`].
    pub async fn get_bool_with_store(
        store: &dyn crate::storage::config_store::ConfigStore,
        key: &str,
    ) -> Result<Option<bool>> {
        let entry = Self::get_with_store(store, key).await?;
        match entry {
            None => Ok(None),
            Some(e) if e.is_valueless() => Ok(Some(true)),
            Some(e) => {
                let v = e.value.to_ascii_lowercase();
                match v.as_str() {
                    "true" | "yes" | "on" | "1" => Ok(Some(true)),
                    "false" | "no" | "off" | "0" => Ok(Some(false)),
                    _ => Err(anyhow!(
                        "invalid value '{}' for key '{}': expected bool (true/false)",
                        if e.encrypted { "<REDACTED>" } else { &e.value },
                        key
                    )),
                }
            }
        }
    }

    /// Get a boolean config value. Normalises `true/yes/on/1` -> `true`,
    /// `false/no/off/0` -> `false`.
    ///
    /// Boundary conditions:
    /// - Returns `Ok(None)` when the key is absent.
    /// - Returns `Ok(Some(true))` for a valueless (implicit-NULL) key.
    /// - Returns `Err` if the value is present but does not match any of the
    ///   recognised tokens.
    /// - Encrypted values display as `<REDACTED>` in the error message so
    ///   ciphertext is not echoed back to the user.
    pub async fn get_bool_with_conn<C: ConnectionTrait>(db: &C, key: &str) -> Result<Option<bool>> {
        let entry = Self::get_with_conn(db, key).await?;
        match entry {
            None => Ok(None),
            Some(e) if e.is_valueless() => Ok(Some(true)),
            Some(e) => {
                let v = e.value.to_ascii_lowercase();
                match v.as_str() {
                    "true" | "yes" | "on" | "1" => Ok(Some(true)),
                    "false" | "no" | "off" | "0" => Ok(Some(false)),
                    _ => Err(anyhow!(
                        "invalid value '{}' for key '{}': expected bool (true/false)",
                        if e.encrypted { "<REDACTED>" } else { &e.value },
                        key
                    )),
                }
            }
        }
    }

    /// Get an integer config value. Supports `k`/`m`/`g` suffixes.
    ///
    /// Multipliers are 1024-based (KiB/MiB/GiB) to mirror `git config --int`
    /// behaviour. Returns `Ok(None)` for missing keys, `Err` for unparseable
    /// values, with the same `<REDACTED>` policy as [`Self::get_bool_with_conn`].
    pub async fn get_int_with_conn<C: ConnectionTrait>(db: &C, key: &str) -> Result<Option<i64>> {
        let entry = Self::get_with_conn(db, key).await?;
        match entry {
            None => Ok(None),
            Some(e) if e.is_valueless() => {
                Err(anyhow!("missing value for key '{}': expected integer", key))
            }
            Some(e) => {
                let s = e.value.trim().to_ascii_lowercase();
                let (num_str, multiplier) = if s.ends_with('k') {
                    (&s[..s.len() - 1], 1024i64)
                } else if s.ends_with('m') {
                    (&s[..s.len() - 1], 1024 * 1024)
                } else if s.ends_with('g') {
                    (&s[..s.len() - 1], 1024 * 1024 * 1024)
                } else {
                    (s.as_str(), 1i64)
                };
                let n: i64 = num_str.parse().map_err(|_| {
                    anyhow!(
                        "invalid value '{}' for key '{}': expected integer",
                        if e.encrypted { "<REDACTED>" } else { &e.value },
                        key
                    )
                })?;
                Ok(Some(n * multiplier))
            }
        }
    }

    // ── Domain helpers (replace old Config methods) ──────────────────────

    /// Get the value of `remote.<remote>.url`.
    ///
    /// Returns a user-friendly `fatal:` error when the key is absent —
    /// commands like `push`/`fetch` rely on this exact message format.
    pub async fn get_remote_url_with_conn<C: ConnectionTrait>(
        db: &C,
        remote: &str,
    ) -> Result<String> {
        let key = format!("remote.{remote}.url");
        match Self::get_with_conn(db, &key).await? {
            Some(entry) => Ok(entry.value),
            None => Err(anyhow!("fatal: No URL configured for remote '{remote}'.")),
        }
    }

    /// Pool-acquiring counterpart of [`Self::get_remote_url_with_conn`].
    pub async fn get_remote_url(remote: &str) -> Result<String> {
        let key = format!("remote.{remote}.url");
        match Self::get(&key).await? {
            Some(entry) => Ok(entry.value),
            None => Err(anyhow!("fatal: No URL configured for remote '{remote}'.")),
        }
    }

    /// Get remote name for a branch from `branch.<branch>.remote`.
    ///
    /// Returns `Ok(None)` for branches that have no upstream configured.
    pub async fn get_remote_with_conn<C: ConnectionTrait>(
        db: &C,
        branch: &str,
    ) -> Result<Option<String>> {
        let key = format!("branch.{branch}.remote");
        Ok(Self::get_with_conn(db, &key).await?.map(|e| e.value))
    }

    /// Pool-acquiring counterpart of [`Self::get_remote_with_conn`].
    pub async fn get_remote(branch: &str) -> Result<Option<String>> {
        let key = format!("branch.{branch}.remote");
        Ok(Self::get(&key).await?.map(|e| e.value))
    }

    /// Get remote for the current HEAD branch.
    ///
    /// Boundary conditions:
    /// - Returns `Ok(None)` when HEAD points to a valid branch but no upstream.
    /// - Returns `Err` when HEAD is detached, since "the current branch's
    ///   remote" is undefined in that state.
    pub async fn get_current_remote_with_conn<C: ConnectionTrait>(
        db: &C,
    ) -> Result<Option<String>> {
        match Head::current_with_conn(db).await {
            Head::Branch(name) => Self::get_remote_with_conn(db, &name).await,
            Head::Detached(_) => Err(anyhow!("fatal: HEAD is detached, cannot get remote")),
        }
    }

    /// Pool-acquiring counterpart of [`Self::get_current_remote_with_conn`].
    pub async fn get_current_remote() -> Result<Option<String>> {
        match Head::current().await {
            Head::Branch(name) => Self::get_remote(&name).await,
            Head::Detached(_) => Err(anyhow!("fatal: HEAD is detached, cannot get remote")),
        }
    }

    /// Get remote URL for the current HEAD branch.
    ///
    /// Returns `Ok(None)` when no upstream is configured. Returns `Err` if
    /// the upstream is set to a remote that itself has no `url` configured
    /// — this is treated as repository corruption.
    pub async fn get_current_remote_url_with_conn<C: ConnectionTrait>(
        db: &C,
    ) -> Result<Option<String>> {
        match Self::get_current_remote_with_conn(db).await? {
            Some(remote) => Ok(Some(Self::get_remote_url_with_conn(db, &remote).await?)),
            None => Ok(None),
        }
    }

    /// Pool-acquiring counterpart of [`Self::get_current_remote_url_with_conn`].
    pub async fn get_current_remote_url() -> Result<Option<String>> {
        match Self::get_current_remote().await? {
            Some(remote) => Ok(Some(Self::get_remote_url(&remote).await?)),
            None => Ok(None),
        }
    }

    /// Enumerate every configured remote and its URL.
    ///
    /// Discovery rule: walks rows under the `remote.` prefix, treating any
    /// key of the form `remote.<name>.url` as a remote definition. Other keys
    /// (`fetch`, `push`, etc.) are ignored here. Returns each remote at most
    /// once, preserving discovery order.
    pub async fn all_remote_configs_with_conn<C: ConnectionTrait>(
        db: &C,
    ) -> Result<Vec<RemoteConfig>> {
        let entries = Self::get_by_prefix_with_conn(db, "remote.").await?;
        let mut remote_names: Vec<String> = Vec::new();
        for e in &entries {
            // Parse "remote.<name>.url" to extract <name>
            if let Some(rest) = e.key.strip_prefix("remote.")
                && let Some((name, suffix)) = rest.rsplit_once('.')
                && suffix == "url"
                && !remote_names.iter().any(|remote| remote == name)
            {
                remote_names.push(name.to_string());
            }
        }
        let mut configs = Vec::new();
        for name in remote_names {
            let url_key = format!("remote.{name}.url");
            if let Some(entry) = entries.iter().find(|e| e.key == url_key) {
                configs.push(RemoteConfig {
                    name: name.clone(),
                    url: entry.value.clone(),
                });
            }
        }
        Ok(configs)
    }

    /// Pool-acquiring counterpart of [`Self::all_remote_configs_with_conn`].
    pub async fn all_remote_configs() -> Result<Vec<RemoteConfig>> {
        let entries = Self::get_by_prefix("remote.").await?;
        let mut remote_names: Vec<String> = Vec::new();
        for e in &entries {
            if let Some(rest) = e.key.strip_prefix("remote.")
                && let Some((name, suffix)) = rest.rsplit_once('.')
                && suffix == "url"
                && !remote_names.iter().any(|remote| remote == name)
            {
                remote_names.push(name.to_string());
            }
        }
        let mut configs = Vec::new();
        for name in remote_names {
            let url_key = format!("remote.{name}.url");
            let url = current_cli_config_override_last(&url_key)
                .map(|entry| entry.value)
                .or_else(|| {
                    entries
                        .iter()
                        .find(|e| e.key == url_key)
                        .map(|e| e.value.clone())
                });
            if let Some(url) = url {
                configs.push(RemoteConfig { name, url });
            }
        }
        Ok(configs)
    }

    /// Get a specific remote's config (`Ok(None)` when no `remote.<name>.url`).
    pub async fn remote_config_with_conn<C: ConnectionTrait>(
        db: &C,
        name: &str,
    ) -> Result<Option<RemoteConfig>> {
        let url_key = format!("remote.{name}.url");
        match Self::get_with_conn(db, &url_key).await? {
            Some(entry) => Ok(Some(RemoteConfig {
                name: name.to_owned(),
                url: entry.value,
            })),
            None => Ok(None),
        }
    }

    /// Pool-acquiring counterpart of [`Self::remote_config_with_conn`].
    pub async fn remote_config(name: &str) -> Result<Option<RemoteConfig>> {
        let url_key = format!("remote.{name}.url");
        match Self::get(&url_key).await? {
            Some(entry) => Ok(Some(RemoteConfig {
                name: name.to_owned(),
                url: entry.value,
            })),
            None => Ok(None),
        }
    }

    /// Get branch tracking configuration (the upstream remote and merge ref).
    ///
    /// Boundary conditions:
    /// - Returns `Ok(None)` when either `branch.<name>.remote` or
    ///   `branch.<name>.merge` is missing. Both must be set together for
    ///   tracking to be valid.
    /// - The returned `merge` field has `refs/heads/` stripped if present so
    ///   callers can compare it directly against short branch names.
    pub async fn branch_config_with_conn<C: ConnectionTrait>(
        db: &C,
        name: &str,
    ) -> Result<Option<BranchConfig>> {
        let remote_key = format!("branch.{name}.remote");
        let merge_key = format!("branch.{name}.merge");
        let remote = Self::get_with_conn(db, &remote_key).await?;
        let merge = Self::get_with_conn(db, &merge_key).await?;
        match (remote, merge) {
            (Some(r), Some(m)) => {
                let mut merge_val = m.value;
                // Strip refs/heads/ prefix if present
                if let Some(stripped) = merge_val.strip_prefix("refs/heads/") {
                    merge_val = stripped.to_string();
                }
                Ok(Some(BranchConfig {
                    name: name.to_owned(),
                    merge: merge_val,
                    remote: r.value,
                }))
            }
            _ => Ok(None),
        }
    }

    /// Pool-acquiring counterpart of [`Self::branch_config_with_conn`].
    pub async fn branch_config(name: &str) -> Result<Option<BranchConfig>> {
        let remote_key = format!("branch.{name}.remote");
        let merge_key = format!("branch.{name}.merge");
        let remote = Self::get(&remote_key).await?;
        let merge = Self::get(&merge_key).await?;
        match (remote, merge) {
            (Some(r), Some(m)) => {
                let mut merge_val = m.value;
                if let Some(stripped) = merge_val.strip_prefix("refs/heads/") {
                    merge_val = stripped.to_string();
                }
                Ok(Some(BranchConfig {
                    name: name.to_owned(),
                    merge: merge_val,
                    remote: r.value,
                }))
            }
            _ => Ok(None),
        }
    }

    /// Remove all config entries for a remote, including its SSH credentials.
    ///
    /// Cascading deletes:
    /// 1. Every `remote.<name>.*` row.
    /// 2. Every `vault.ssh.<name>.*` row (private keys, host fingerprints).
    ///
    /// Boundary condition: returns `Err("fatal: No such remote ...")` when the
    /// `remote.<name>.*` namespace is empty. The SSH cleanup never errors on
    /// its own — orphan vault rows are tolerated.
    pub async fn remove_remote_with_conn<C: ConnectionTrait>(db: &C, name: &str) -> Result<()> {
        let prefix = format!("remote.{name}.");
        let entries = config_kv::Entity::find()
            .filter(config_kv::Column::Key.starts_with(&prefix))
            .all(db)
            .await
            .context("failed to query remote entries for removal")?;

        if entries.is_empty() {
            return Err(anyhow!("fatal: No such remote: {name}"));
        }

        for entry in entries {
            entry
                .delete(db)
                .await
                .context("failed to delete remote entry")?;
        }

        // Also clean up SSH keys for this remote
        let ssh_prefix = format!("vault.ssh.{name}.");
        let ssh_entries = config_kv::Entity::find()
            .filter(config_kv::Column::Key.starts_with(&ssh_prefix))
            .all(db)
            .await
            .context("failed to query SSH key entries for removal")?;
        for entry in ssh_entries {
            entry
                .delete(db)
                .await
                .context("failed to delete SSH key entry")?;
        }

        Ok(())
    }

    /// Pool-acquiring counterpart of [`Self::remove_remote_with_conn`].
    pub async fn remove_remote(name: &str) -> Result<()> {
        match crate::storage::runtime::detect_current_repo_backend().map_err(|err| anyhow!(err))? {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::remove_remote_with_store(&*store, name).await
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::remove_remote_with_conn(&db, name).await
            }
        }
    }

    /// Storage-trait counterpart of [`Self::remove_remote_with_conn`].
    pub async fn remove_remote_with_store(
        store: &dyn crate::storage::config_store::ConfigStore,
        name: &str,
    ) -> Result<()> {
        let prefix = format!("remote.{name}.");
        let entries = Self::get_by_prefix_with_store(store, &prefix).await?;
        let matching: Vec<_> = entries
            .into_iter()
            .filter(|entry| remote_namespace_variable(&entry.key, name).is_some())
            .collect();
        if matching.is_empty() {
            return Err(anyhow!("fatal: No such remote: '{name}'"));
        }
        let mut keys_to_unset: BTreeSet<String> = matching.into_iter().map(|e| e.key).collect();
        let ssh_prefix = format!("vault.ssh.{name}.");
        for entry in Self::get_by_prefix_with_store(store, &ssh_prefix).await? {
            if ssh_remote_namespace_variable(&entry.key, name).is_some() {
                keys_to_unset.insert(entry.key);
            }
        }
        for key in keys_to_unset {
            Self::unset_all_with_store(store, &key).await?;
        }
        Ok(())
    }

    /// Rename a remote, updating all related config entries atomically.
    ///
    /// Performs three cascading rewrites:
    /// 1. `remote.<old>.*` keys are renamed to `remote.<new>.*`.
    ///    Fetch refspec destinations under `refs/remotes/<old>/` are rewritten
    ///    to the new tracking namespace at the same time.
    /// 2. Any `branch.*.remote = <old>` value is updated to `<new>`.
    /// 3. `vault.ssh.<old>.*` SSH key namespace is renamed to
    ///    `vault.ssh.<new>.*` so credentials follow the rename.
    ///
    /// Boundary conditions:
    /// - Returns `Err` if `<old>` does not exist or `<new>` already exists,
    ///   matching git's "fatal: ..." error format.
    /// - This function is *not* atomic across rewrites. Wrap in a sea-orm
    ///   transaction (and call this `_with_conn` variant with `txn`) when
    ///   atomicity matters.
    pub async fn rename_remote_with_conn<C: ConnectionTrait>(
        db: &C,
        old: &str,
        new: &str,
    ) -> Result<()> {
        // Validate the complete namespaces, not only `.url`: a push-only
        // remote is still renameable, and any target-side key must block the
        // rename instead of being silently merged into the new section.
        let old_prefix = format!("remote.{old}.");
        let new_prefix = format!("remote.{new}.");
        let entries = config_kv::Entity::find()
            .filter(config_kv::Column::Key.starts_with(&old_prefix))
            .all(db)
            .await
            .context("failed to query source remote entries for rename")?
            .into_iter()
            .filter(|entry| remote_namespace_variable(&entry.key, old).is_some())
            .collect::<Vec<_>>();
        if entries.is_empty() {
            return Err(anyhow!("fatal: No such remote: {old}"));
        }
        let target_entries = config_kv::Entity::find()
            .filter(config_kv::Column::Key.starts_with(&new_prefix))
            .all(db)
            .await
            .context("failed to query target remote entries for rename")?
            .into_iter()
            .filter(|entry| remote_namespace_variable(&entry.key, new).is_some())
            .collect::<Vec<_>>();
        if !target_entries.is_empty() {
            return Err(anyhow!("fatal: remote {new} already exists."));
        }
        let ssh_old_prefix = format!("vault.ssh.{old}.");
        let ssh_new_prefix = format!("vault.ssh.{new}.");
        let existing_target_ssh_entries = config_kv::Entity::find()
            .filter(config_kv::Column::Key.starts_with(&ssh_new_prefix))
            .all(db)
            .await
            .context("failed to query target SSH key entries for rename")?
            .into_iter()
            .filter(|entry| ssh_remote_namespace_variable(&entry.key, new).is_some())
            .collect::<Vec<_>>();
        if !existing_target_ssh_entries.is_empty() {
            return Err(anyhow!(
                "fatal: SSH key namespace for remote '{new}' already exists"
            ));
        }

        // Rename remote.old.* → remote.new.*
        for entry in entries {
            let new_key = entry.key.replacen(&old_prefix, &new_prefix, 1);
            let new_value = if remote_namespace_variable(&entry.key, old)
                .is_some_and(|variable| variable.eq_ignore_ascii_case("fetch"))
            {
                rewrite_fetch_refspec_destination(&entry.value, old, new)
            } else {
                entry.value.clone()
            };
            let mut active: config_kv::ActiveModel = entry.into();
            active.key = Set(new_key);
            active.value = Set(new_value);
            active
                .update(db)
                .await
                .context("failed to rename remote entry")?;
        }

        // Update branch.*.remote and branch.*.pushRemote values that reference
        // the old name (Git rewrites both; the pushRemote suffix is matched
        // case-insensitively because `git config --list` lowercases it).
        let branch_entries = Self::get_by_prefix_with_conn(db, "branch.").await?;
        for be in branch_entries {
            let is_upstream = be.key.ends_with(".remote");
            let is_push_remote = be
                .key
                .strip_prefix("branch.")
                .and_then(|k| k.rsplit_once('.'))
                .map(|(_, var)| var.eq_ignore_ascii_case("pushRemote"))
                .unwrap_or(false);
            if (is_upstream || is_push_remote) && be.value == old {
                let rows = config_kv::Entity::find()
                    .filter(config_kv::Column::Key.eq(&be.key))
                    .filter(config_kv::Column::Value.eq(old))
                    .all(db)
                    .await
                    .context("failed to query branch remote entries")?;
                for row in rows {
                    let mut active: config_kv::ActiveModel = row.into();
                    active.value = Set(new.to_owned());
                    active
                        .update(db)
                        .await
                        .context("failed to update branch remote")?;
                }
            }
        }

        // Rewrite a repository-scoped `remote.pushDefault` that names the old
        // remote (Git rewrites local-scope pushDefault; global/system are left
        // for the caller to warn about).
        let push_default_rows = config_kv::Entity::find()
            .filter(config_kv::Column::Key.starts_with("remote."))
            .all(db)
            .await
            .context("failed to query pushDefault entries for rename")?
            .into_iter()
            .filter(|e| {
                e.key
                    .strip_prefix("remote.")
                    .map(|var| var.eq_ignore_ascii_case("pushDefault"))
                    .unwrap_or(false)
                    && e.value == old
            })
            .collect::<Vec<_>>();
        for row in push_default_rows {
            let mut active: config_kv::ActiveModel = row.into();
            active.value = Set(new.to_owned());
            active
                .update(db)
                .await
                .context("failed to update remote.pushDefault")?;
        }

        // Cascade SSH key rename: vault.ssh.old.* → vault.ssh.new.*
        let ssh_entries = config_kv::Entity::find()
            .filter(config_kv::Column::Key.starts_with(&ssh_old_prefix))
            .all(db)
            .await
            .context("failed to query SSH key entries for rename")?
            .into_iter()
            .filter(|entry| ssh_remote_namespace_variable(&entry.key, old).is_some())
            .collect::<Vec<_>>();
        for entry in ssh_entries {
            let new_key = entry.key.replacen(&ssh_old_prefix, &ssh_new_prefix, 1);
            let mut active: config_kv::ActiveModel = entry.into();
            active.key = Set(new_key);
            active
                .update(db)
                .await
                .context("failed to rename SSH key entry")?;
        }

        Ok(())
    }

    /// Storage-trait counterpart of [`Self::rename_remote_with_conn`].
    pub async fn rename_remote_with_store(
        store: &dyn crate::storage::config_store::ConfigStore,
        old: &str,
        new: &str,
    ) -> Result<()> {
        let old_prefix = format!("remote.{old}.");
        let new_prefix = format!("remote.{new}.");
        let entries: Vec<_> = Self::get_by_prefix_with_store(store, &old_prefix)
            .await?
            .into_iter()
            .filter(|entry| remote_namespace_variable(&entry.key, old).is_some())
            .collect();
        if entries.is_empty() {
            return Err(anyhow!("fatal: No such remote: {old}"));
        }
        let target_exists = Self::get_by_prefix_with_store(store, &new_prefix)
            .await?
            .into_iter()
            .any(|entry| remote_namespace_variable(&entry.key, new).is_some());
        if target_exists {
            return Err(anyhow!("fatal: remote {new} already exists."));
        }
        let ssh_old_prefix = format!("vault.ssh.{old}.");
        let ssh_new_prefix = format!("vault.ssh.{new}.");
        let target_ssh_exists = Self::get_by_prefix_with_store(store, &ssh_new_prefix)
            .await?
            .into_iter()
            .any(|entry| ssh_remote_namespace_variable(&entry.key, new).is_some());
        if target_ssh_exists {
            return Err(anyhow!(
                "fatal: SSH key namespace for remote '{new}' already exists"
            ));
        }

        let old_keys: BTreeSet<String> = entries.iter().map(|e| e.key.clone()).collect();
        for key in &old_keys {
            Self::unset_all_with_store(store, key).await?;
        }
        for entry in entries {
            let new_key = entry.key.replacen(&old_prefix, &new_prefix, 1);
            let new_value = if remote_namespace_variable(&entry.key, old)
                .is_some_and(|variable| variable.eq_ignore_ascii_case("fetch"))
            {
                rewrite_fetch_refspec_destination(&entry.value, old, new)
            } else {
                entry.value
            };
            Self::add_with_store(store, &new_key, &new_value, entry.encrypted).await?;
        }

        for be in Self::get_by_prefix_with_store(store, "branch.").await? {
            let is_upstream = be.key.ends_with(".remote");
            let is_push_remote = be
                .key
                .strip_prefix("branch.")
                .and_then(|k| k.rsplit_once('.'))
                .map(|(_, var)| var.eq_ignore_ascii_case("pushRemote"))
                .unwrap_or(false);
            if (is_upstream || is_push_remote) && be.value == old {
                Self::set_with_store(store, &be.key, new, be.encrypted).await?;
            }
        }
        for entry in Self::get_by_prefix_with_store(store, "remote.").await? {
            if entry
                .key
                .strip_prefix("remote.")
                .is_some_and(|var| var.eq_ignore_ascii_case("pushDefault"))
                && entry.value == old
            {
                Self::set_with_store(store, &entry.key, new, entry.encrypted).await?;
            }
        }
        let ssh_entries: Vec<_> = Self::get_by_prefix_with_store(store, &ssh_old_prefix)
            .await?
            .into_iter()
            .filter(|entry| ssh_remote_namespace_variable(&entry.key, old).is_some())
            .collect();
        let ssh_old_keys: BTreeSet<String> = ssh_entries.iter().map(|e| e.key.clone()).collect();
        for key in &ssh_old_keys {
            Self::unset_all_with_store(store, key).await?;
        }
        for entry in ssh_entries {
            let new_key = entry.key.replacen(&ssh_old_prefix, &ssh_new_prefix, 1);
            Self::add_with_store(store, &new_key, &entry.value, entry.encrypted).await?;
        }
        Ok(())
    }

    /// Pool-acquiring counterpart of [`Self::rename_remote_with_conn`].
    pub async fn rename_remote(old: &str, new: &str) -> Result<()> {
        match crate::storage::runtime::detect_current_repo_backend().map_err(|err| anyhow!(err))? {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                    .await
                    .map_err(|err| anyhow!(err))?;
                Self::rename_remote_with_store(&*store, old, new).await
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::rename_remote_with_conn(&db, old, new).await
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Environment variable resolution
// ─────────────────────────────────────────────────────────────────────────────

/// Decrypt a hex-encoded ciphertext using the vault unseal key for the given scope.
///
/// `scope` should be `"local"` (current repo's `.libra/libra.db`) or `"global"`
/// (`~/.libra/config.db`). Returns `Err` if the vault for that scope is sealed
/// or the ciphertext is malformed.
pub async fn decrypt_value(hex_ciphertext: &str, scope: &str) -> Result<String> {
    let unseal_key = load_unseal_key_for_scope(scope)
        .await
        .ok_or_else(|| anyhow!("vault not initialized for {scope} scope — cannot decrypt value"))?;
    decrypt_value_with_unseal_key(hex_ciphertext, &unseal_key)
}

/// Decrypt a value using the unseal key tied to a specific local target.
///
/// Used when the resolution chain points at a non-default repository (for
/// example when `libra config --file path/to/db get`). Returns `Err` if the
/// requested vault is sealed or has no unseal key.
async fn decrypt_value_for_local_target(
    hex_ciphertext: &str,
    local_target: LocalIdentityTarget<'_>,
) -> Result<String> {
    let unseal_key = match local_target {
        LocalIdentityTarget::CurrentRepo => {
            crate::internal::vault::load_unseal_key_for_scope("local").await
        }
        LocalIdentityTarget::ExplicitDb(db_path) => {
            crate::internal::vault::load_unseal_key_for_db_path(db_path).await
        }
        LocalIdentityTarget::None => None,
    }
    .ok_or_else(|| anyhow!("vault not initialized for local scope — cannot decrypt value"))?;

    decrypt_value_with_unseal_key(hex_ciphertext, &unseal_key)
}

/// Hex-decode `hex_ciphertext` and pass the bytes to [`decrypt_token`].
///
/// Centralised here so that scope-aware decrypt paths share the same hex
/// parsing and error wrapping.
fn decrypt_value_with_unseal_key(hex_ciphertext: &str, unseal_key: &[u8]) -> Result<String> {
    let ciphertext =
        hex::decode(hex_ciphertext).context("failed to decode encrypted config value hex")?;
    decrypt_token(unseal_key, &ciphertext)
}

/// Encrypt a value using the vault unseal key for the given scope.
/// Returns the hex-encoded ciphertext.
///
/// Used by `libra config set`/`add` when the key is sensitive
/// (see [`is_sensitive_key`]) or `--encrypted` was passed.
pub async fn encrypt_value(value: &str, scope: &str) -> Result<String> {
    let unseal_key = load_unseal_key_for_scope(scope)
        .await
        .ok_or_else(|| anyhow!("vault not initialized for {scope} scope — cannot encrypt value"))?;
    let ciphertext = encrypt_token(&unseal_key, value.as_bytes())?;
    Ok(hex::encode(ciphertext))
}

/// Resolve an environment variable by priority chain.
///
/// Functional scope:
/// 1. System environment variable (`std::env::var`)
/// 2. Local config (`vault.env.<name>` in `.libra/libra.db`)
/// 3. Global config (`vault.env.<name>` in `~/.libra/config.db`)
///
/// Boundary conditions:
/// - `name` is the raw env var name (e.g. `"GEMINI_API_KEY"`).
/// - Returns `Ok(None)` only when *all three* sources are exhausted.
/// - Returns `Err` if a vault/DB query fails (a hard error — not the same
///   as "not configured").
pub async fn resolve_env(name: &str) -> Result<Option<String>> {
    resolve_env_for_target(name, LocalIdentityTarget::CurrentRepo).await
}

/// Synchronous wrapper around [`resolve_env`] for call sites that cannot become
/// async (e.g. sync constructors inside otherwise-async pipelines, or
/// closures threaded through `Fn(&str) -> Option<String>` lookup helpers).
///
/// Functional scope:
/// - Checks `std::env::var(name)` first — the common fast path that does not
///   need a tokio runtime.
/// - When the env var is unset, spawns a private std-thread that owns a
///   single-purpose tokio runtime, drives the async [`resolve_env_for_target`]
///   call against [`LocalIdentityTarget::CurrentRepo`], and returns the
///   resolved value to the caller. This mirrors the pattern in
///   `src/utils/client_storage.rs::resolve_env_sync` and is intentionally
///   isolated from any caller-owned tokio runtime.
///
/// Returns `Ok(None)` only when the process env, the local repo's
/// `.libra/libra.db`, and the global `~/.libra/config.db` all lack the value.
/// Returns `Err` when the worker thread crashed before sending OR when the
/// underlying async resolver returned an error (e.g. corrupt SQLite, or a
/// schema *newer* than this binary supports — pending migrations are now
/// applied automatically on connect, but an unsupported-future schema still
/// bubbles up here so storage / provider init paths can surface an
/// "install a newer Libra" hint rather than silently treating a
/// vault-configured key as missing).
///
/// Prefer the async [`resolve_env`] when the caller is already inside an
/// async context — that avoids the per-call thread spawn.
pub fn resolve_env_sync(name: &str) -> anyhow::Result<Option<String>> {
    if let Ok(val) = std::env::var(name)
        && !val.trim().is_empty()
    {
        return Ok(Some(val));
    }

    let owned = name.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> anyhow::Result<Option<String>> {
            let runtime = tokio::runtime::Runtime::new()
                .map_err(|err| anyhow::anyhow!("failed to create tokio runtime: {err}"))?;
            runtime.block_on(resolve_env_for_target(
                &owned,
                LocalIdentityTarget::CurrentRepo,
            ))
        })();
        let _ = tx.send(result);
    });
    rx.recv()
        .map_err(|_| anyhow::anyhow!("resolve_env_sync worker for '{name}' exited unexpectedly"))?
}

/// Required-value wrapper over [`resolve_env_sync`]: returns `Ok(value)`
/// when the variable is set in the process env, the local repo's
/// `.libra/libra.db`, or the global `~/.libra/config.db`, and a single
/// actionable error otherwise. Provider clients use this for the
/// API-key class of variables where missing means the provider cannot
/// initialise.
/// [`resolve_env_sync`] with an explicit repository directory for the
/// repo-local layer (plan-20260825 PS-06 terra R2): the session target's
/// vault (`--repo` / `--cwd`) participates instead of whatever repository
/// the process cwd happens to be inside. Falls back to the global/process
/// layers when the directory holds no repository.
pub fn resolve_env_sync_for_dir(
    name: &str,
    dir: &std::path::Path,
) -> anyhow::Result<Option<String>> {
    if let Ok(val) = std::env::var(name)
        && !val.trim().is_empty()
    {
        return Ok(Some(val));
    }
    let local_db = crate::utils::util::try_get_storage_path(Some(dir.to_path_buf()))
        .ok()
        .map(|storage| storage.join(crate::utils::util::DATABASE));
    let owned = name.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> anyhow::Result<Option<String>> {
            let runtime = tokio::runtime::Runtime::new()
                .map_err(|err| anyhow::anyhow!("failed to create tokio runtime: {err}"))?;
            let target = match &local_db {
                Some(db) => LocalIdentityTarget::ExplicitDb(db),
                None => LocalIdentityTarget::None,
            };
            runtime.block_on(resolve_env_for_target(&owned, target))
        })();
        let _ = tx.send(result);
    });
    rx.recv().map_err(|_| {
        anyhow::anyhow!("resolve_env_sync_for_dir worker for '{name}' exited unexpectedly")
    })?
}

pub fn resolve_required_env_sync(name: &str) -> anyhow::Result<String> {
    match resolve_env_sync(name)? {
        Some(value) => Ok(value),
        None => Err(anyhow::anyhow!(
            "environment variable `{name}` is not set — export it or store it in libra config (`libra config set vault.env.{name} <value>`)"
        )),
    }
}

/// Optional-value wrapper over [`resolve_env_sync`]. Identical to
/// [`resolve_env_sync`]; provided as a named alias so callers can
/// document at the call site that the variable is optional and
/// `Ok(None)` is the success path.
pub fn resolve_optional_env_sync(name: &str) -> anyhow::Result<Option<String>> {
    resolve_env_sync(name)
}

/// Resolve an environment variable using an explicit local config target.
///
/// Same priority chain as [`resolve_env`] but lets callers point at a
/// non-default repo (e.g. when running `libra config --file ...`). The local
/// scope can also be skipped entirely with [`LocalIdentityTarget::None`].
pub async fn resolve_env_for_target(
    name: &str,
    local_target: LocalIdentityTarget<'_>,
) -> Result<Option<String>> {
    Ok(locate_env_for_target(name, local_target)
        .await?
        .map(|(value, _layer)| value))
}

/// Which layer of the credential chain produced a value
/// (plan-20260825 PS-06). Layer names are user-facing (auto-selection
/// notes and ambiguity listings) and never carry the value itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EnvHitLayer {
    ProcessEnvironment,
    RepoLocalVault,
    GlobalVault,
}

impl EnvHitLayer {
    pub fn as_str(self) -> &'static str {
        match self {
            EnvHitLayer::ProcessEnvironment => "process environment",
            EnvHitLayer::RepoLocalVault => "repo-local vault",
            EnvHitLayer::GlobalVault => "global vault",
        }
    }
}

/// [`resolve_env_for_target`] with the hit layer attached — the priority
/// chain is identical (process env → repo-local vault → global vault) and
/// the resolver delegates here, so the two can never drift.
pub async fn locate_env_for_target(
    name: &str,
    local_target: LocalIdentityTarget<'_>,
) -> Result<Option<(String, EnvHitLayer)>> {
    // An empty value can never authenticate: every source treats it as a
    // MISS and falls through to the next layer (plan-20260825 PS-06 terra
    // R5) — filtering only the final result would hide a usable key in a
    // lower layer behind an empty upper one.
    // 1. System environment variable — per-process override (12-Factor)
    if let Ok(val) = std::env::var(name)
        && !val.trim().is_empty()
    {
        return Ok(Some((val, EnvHitLayer::ProcessEnvironment)));
    }

    let vault_key = format!("vault.env.{name}");

    // 2. Local config (vault.env.*)
    if let Some(value) = local_env_value_for_target(local_target, &vault_key).await?
        && !value.trim().is_empty()
    {
        return Ok(Some((value, EnvHitLayer::RepoLocalVault)));
    }

    // 3. Global config — lowest priority
    Ok(global_env_value(name, &vault_key)
        .await?
        .filter(|value| !value.trim().is_empty())
        .map(|value| (value, EnvHitLayer::GlobalVault)))
}

/// Where the active global configuration database came from.
///
/// The string forms are part of the `libra config path --json` and
/// `libra config doctor --global-schema` contracts (ADR-GCX-06); do not rename
/// an existing value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalConfigPathSource {
    /// `LIBRA_CONFIG_GLOBAL_DB` was set (tests/sandboxes; never migrated).
    EnvOverride,
    /// An absolute `XDG_CONFIG_HOME` was used.
    XdgConfigHome,
    /// `<home>/.config/libra` was used.
    HomeConfig,
    /// The legacy `<home>/.libra/config.db` is still active (migration pending).
    LegacyHome,
}

impl GlobalConfigPathSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EnvOverride => "LIBRA_CONFIG_GLOBAL_DB",
            Self::XdgConfigHome => "xdg",
            Self::HomeConfig => "home",
            Self::LegacyHome => "legacy",
        }
    }
}

/// Fully resolved global configuration state.
///
/// `path` is the active database; `new_path` is where the XDG-based layout
/// expects it. When `migration_pending` is true the active path is the legacy
/// `~/.libra/config.db` and a future release migrates it automatically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalConfigResolution {
    pub path: std::path::PathBuf,
    pub source: GlobalConfigPathSource,
    pub new_path: Option<std::path::PathBuf>,
    pub new_exists: bool,
    pub legacy_path: Option<std::path::PathBuf>,
    pub legacy_exists: bool,
    pub migration_pending: bool,
}

/// The platform-consistent global configuration directory (`<config>/libra`).
///
/// Rule (ADR-GCX-01): an absolute `XDG_CONFIG_HOME` wins; otherwise
/// `<home>/.config/libra` on every platform (Linux, macOS and Windows alike).
/// A relative `XDG_CONFIG_HOME` is ignored per the XDG basedir spec.
fn global_config_dir_with_source() -> Option<(std::path::PathBuf, GlobalConfigPathSource)> {
    config_dir_from(
        crate::utils::util::home_dir(),
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
    )
}

/// Pure form of [`global_config_dir_with_source`] so the no-home branch is
/// unit-testable without depending on the process passwd database.
fn config_dir_from(
    home: Option<std::path::PathBuf>,
    xdg_config_home: Option<&std::ffi::OsStr>,
) -> Option<(std::path::PathBuf, GlobalConfigPathSource)> {
    if let Some(raw) = xdg_config_home {
        let path = std::path::PathBuf::from(raw);
        if path.is_absolute() && !path.as_os_str().is_empty() {
            return Some((path.join("libra"), GlobalConfigPathSource::XdgConfigHome));
        }
        tracing::debug!(
            value = %path.display(),
            "ignoring relative XDG_CONFIG_HOME for the global config directory"
        );
    }
    home.map(|home| {
        (
            home.join(".config").join("libra"),
            GlobalConfigPathSource::HomeConfig,
        )
    })
}

/// The XDG-based global configuration directory, independent of legacy state.
pub fn global_config_dir() -> Option<std::path::PathBuf> {
    global_config_dir_with_source().map(|(dir, _)| dir)
}

/// The legacy per-home database (`<home>/.libra/config.db`).
pub fn legacy_global_config_path() -> Option<std::path::PathBuf> {
    crate::utils::util::home_dir().map(|home| home.join(".libra").join("config.db"))
}

/// Explicit `GIT_CONFIG_GLOBAL` / `GIT_CONFIG_SYSTEM` override recognized by
/// Git: the null device disables the scope, while any other path names an INI
/// configuration file that replaces Libra's database for reads.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GitConfigEnvOverride {
    Disabled,
    File(PathBuf),
}

fn is_windows_null_device_path(value: &str) -> bool {
    cfg!(windows) && (value.eq_ignore_ascii_case("NUL") || value.eq_ignore_ascii_case(r"\\.\NUL"))
}

fn git_config_env_override(var: &str) -> Option<GitConfigEnvOverride> {
    let raw = std::env::var_os(var)?;
    let text = raw.to_string_lossy();
    if text.is_empty() || text == "/dev/null" || is_windows_null_device_path(&text) {
        Some(GitConfigEnvOverride::Disabled)
    } else {
        Some(GitConfigEnvOverride::File(PathBuf::from(raw)))
    }
}

fn git_config_global_env_override() -> Option<GitConfigEnvOverride> {
    git_config_env_override("GIT_CONFIG_GLOBAL")
}

fn git_config_system_env_override() -> Option<GitConfigEnvOverride> {
    git_config_env_override("GIT_CONFIG_SYSTEM")
}

fn git_config_global_disabled() -> bool {
    matches!(
        git_config_global_env_override(),
        Some(GitConfigEnvOverride::Disabled)
    )
}

fn git_config_system_disabled() -> bool {
    matches!(
        git_config_system_env_override(),
        Some(GitConfigEnvOverride::Disabled)
    ) || std::env::var("GIT_CONFIG_NOSYSTEM")
        .ok()
        .and_then(|raw| parse_git_config_bool(&raw))
        .unwrap_or(false)
}

fn git_config_env_override_for_role(role: DatabaseRole) -> Option<GitConfigEnvOverride> {
    match role {
        DatabaseRole::GlobalConfig => git_config_global_env_override(),
        DatabaseRole::SystemConfig => git_config_system_env_override(),
        DatabaseRole::Repository | DatabaseRole::Derived | DatabaseRole::Capture => None,
    }
}

async fn read_git_config_env_entries(role: DatabaseRole) -> Result<Option<Vec<ConfigKvEntry>>> {
    if role == DatabaseRole::SystemConfig && git_config_system_disabled() {
        return Ok(Some(Vec::new()));
    }
    let Some(override_source) = git_config_env_override_for_role(role) else {
        return Ok(None);
    };
    let path = match override_source {
        GitConfigEnvOverride::Disabled => return Ok(Some(Vec::new())),
        GitConfigEnvOverride::File(path) => path,
    };
    let ctx = resolve_include_context(LocalIdentityTarget::CurrentRepo).await;
    let budget = MAX_CONFIG_INCLUDE_BYTES.saturating_mul(
        u64::try_from(MAX_CONFIG_INCLUDE_DEPTH)
            .unwrap_or(0)
            .saturating_add(1),
    );
    let entries = load_git_config_file_with_includes_bounded(&path, &ctx, budget, false)
        .with_context(|| {
            format!(
                "failed to read {} config file '{}'",
                if role == DatabaseRole::GlobalConfig {
                    "global"
                } else {
                    "system"
                },
                path.display()
            )
        })?;
    Ok(Some(
        entries
            .into_iter()
            .map(|entry| entry.to_config_kv_entry())
            .collect(),
    ))
}

fn is_worktree_config_db_path(db_path: &Path) -> bool {
    crate::internal::scoped_config::ConfigScope::Worktree
        .get_config_path()
        .is_some_and(|worktree_path| worktree_path.as_path() == db_path)
        || db_path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "config-worktree")
}

async fn read_git_config_env_entries_for_db_path(
    db_path: &Path,
    role: DatabaseRole,
) -> Result<Option<Vec<ConfigKvEntry>>> {
    if role == DatabaseRole::GlobalConfig && is_worktree_config_db_path(db_path) {
        return Ok(None);
    }
    read_git_config_env_entries(role).await
}

/// Whether `GIT_CONFIG_GLOBAL` / `GIT_CONFIG_SYSTEM` supplies the read source
/// for `scope` (including a null-device disable).
pub fn git_config_env_scope_active(scope: crate::internal::scoped_config::ConfigScope) -> bool {
    match scope {
        crate::internal::scoped_config::ConfigScope::Global => {
            git_config_global_env_override().is_some()
        }
        crate::internal::scoped_config::ConfigScope::System => {
            git_config_system_disabled() || git_config_system_env_override().is_some()
        }
        _ => false,
    }
}

/// Read all entries supplied by an explicit `GIT_CONFIG_GLOBAL` /
/// `GIT_CONFIG_SYSTEM` INI override. `None` means no override applies; an
/// empty vector means the scope is explicitly disabled.
pub async fn read_git_config_env_scope_entries(
    scope: crate::internal::scoped_config::ConfigScope,
) -> Result<Option<Vec<ConfigKvEntry>>> {
    match scope {
        crate::internal::scoped_config::ConfigScope::Global => {
            read_git_config_env_entries(DatabaseRole::GlobalConfig).await
        }
        crate::internal::scoped_config::ConfigScope::System => {
            read_git_config_env_entries(DatabaseRole::SystemConfig).await
        }
        _ => Ok(None),
    }
}

pub fn config_key_matches(actual: &str, requested: &str) -> bool {
    git_config_key_matches(actual, requested)
}

/// Resolve the global config database plus its provenance.
///
/// Boundary conditions (ADR-GCX-01):
/// - A non-empty `LIBRA_CONFIG_GLOBAL_DB` wins verbatim and disables any legacy
///   fallback (integration tests / sandboxes rely on this).
/// - Otherwise the XDG-based path is active when it exists, or when no legacy
///   database exists yet.
/// - A new-layout path that is missing while `<home>/.libra/config.db` exists
///   falls back to the legacy file (read and write stay on one file) and flags
///   `migration_pending`.
/// - A new-layout path whose ancestor is uninspectable fails closed on the new
///   path instead of reviving the legacy downgrade backup.
/// - Returns `None` when no config directory can be discovered.
pub fn global_config_resolution() -> Option<GlobalConfigResolution> {
    let legacy_path = legacy_global_config_path();
    let legacy_exists = legacy_path.as_deref().is_some_and(std::path::Path::exists);

    if let Some(raw) = std::env::var_os("LIBRA_CONFIG_GLOBAL_DB")
        && !raw.is_empty()
    {
        let path = std::path::PathBuf::from(raw);
        let new_path = global_config_dir().map(|dir| dir.join("config.db"));
        let new_exists = new_path.as_deref().is_some_and(std::path::Path::exists);
        return Some(GlobalConfigResolution {
            path,
            source: GlobalConfigPathSource::EnvOverride,
            new_path,
            new_exists,
            legacy_path,
            legacy_exists,
            migration_pending: false,
        });
    }

    let (dir, dir_source) = global_config_dir_with_source()?;
    let new_path = dir.join("config.db");
    // An uninspectable new layout must not silently revive the legacy file;
    // let a later access fail closed on the authoritative new path instead.
    let new_exists = inspect_database_path(&new_path).unwrap_or(true);

    if !new_exists && legacy_exists {
        let path = legacy_path.clone()?;
        return Some(GlobalConfigResolution {
            path,
            source: GlobalConfigPathSource::LegacyHome,
            new_path: Some(new_path),
            new_exists,
            legacy_path,
            legacy_exists,
            migration_pending: true,
        });
    }

    Some(GlobalConfigResolution {
        path: new_path.clone(),
        source: dir_source,
        new_path: Some(new_path),
        new_exists,
        legacy_path,
        legacy_exists,
        migration_pending: false,
    })
}

/// One-line actionable notice for the legacy global config layout, or `None`
/// when the active layout is already the XDG one.
pub fn legacy_global_config_notice(resolution: &GlobalConfigResolution) -> Option<String> {
    if !resolution.migration_pending {
        return None;
    }
    let legacy = resolution.path.display();
    let new = resolution
        .new_path
        .as_deref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "<config dir>/libra/config.db".to_string());
    Some(format!(
        "global configuration is still at '{legacy}'; the next command that reads or writes it \
         moves it to '{new}' automatically (the legacy file is kept as a downgrade backup)"
    ))
}

/// Resolve the active global config database path (see [`global_config_resolution`]).
pub(crate) fn global_config_path() -> Option<std::path::PathBuf> {
    global_config_resolution().map(|resolution| resolution.path)
}

/// Inspect whether a database path exists without collapsing an uninspectable
/// ancestor into "absent". Windows reports a child below a regular file as
/// `NotFound`, unlike Unix's `ENOTDIR`; walking existing ancestors preserves
/// the fail-closed distinction on both platforms.
fn inspect_database_path(path: &Path) -> Result<bool> {
    for ancestor in path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        match std::fs::metadata(ancestor) {
            Ok(metadata) if !metadata.is_dir() => {
                anyhow::bail!(
                    "failed to inspect config database '{}': ancestor '{}' is not a directory",
                    path.display(),
                    ancestor.display()
                );
            }
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to inspect config database '{}'", path.display())
                });
            }
        }
    }
    path.try_exists()
        .with_context(|| format!("failed to inspect config database '{}'", path.display()))
}

/// Resolve a global configuration database for a non-mutating probe.
///
/// This deliberately does not run the legacy migration. Unlike
/// [`global_config_path`], it preserves metadata errors while deciding whether
/// the XDG database exists: treating an inaccessible new path as absent would
/// incorrectly revive the legacy downgrade backup. Callers that intentionally
/// degrade storage failures to a miss must do so *after* this function returns
/// the error, never by falling back to the legacy path.
pub(crate) fn global_config_path_without_creation() -> Result<Option<std::path::PathBuf>> {
    if let Some(override_source) = git_config_global_env_override() {
        return Ok(match override_source {
            GitConfigEnvOverride::Disabled => None,
            GitConfigEnvOverride::File(path) => Some(path),
        });
    }
    if let Some(raw) = std::env::var_os("LIBRA_CONFIG_GLOBAL_DB")
        && !raw.is_empty()
    {
        // An explicit override is authoritative and has never participated in
        // legacy migration or fallback.
        return Ok(Some(std::path::PathBuf::from(raw)));
    }

    let Some((dir, _)) = global_config_dir_with_source() else {
        return Ok(None);
    };
    let new_path = dir.join("config.db");
    match inspect_database_path(&new_path)? {
        true => Ok(Some(new_path)),
        false => {
            let Some(legacy_path) = legacy_global_config_path() else {
                return Ok(Some(new_path));
            };
            if legacy_path.try_exists().with_context(|| {
                format!(
                    "failed to inspect legacy config database '{}'",
                    legacy_path.display()
                )
            })? {
                Ok(Some(legacy_path))
            } else {
                Ok(Some(new_path))
            }
        }
    }
}

/// Why the global configuration database is being resolved.
///
/// The distinction only matters when the one-time legacy migration (GCX-02)
/// fails: a read may continue against the untouched legacy file, while a write
/// must fail closed so the two layouts can never diverge (ADR-GCX-02 §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GlobalConfigAccess {
    Read,
    Write,
}

/// The first migration failure seen in this process.
///
/// A migration that failed once has failed for the rest of the process: the
/// configuration directory does not become writable mid-command. Remembering
/// the reason keeps every later access cheap — retrying could otherwise wait
/// on the migration lock again on every single cascaded read — and keeps the
/// advice to one warning instead of one per config value.
static MIGRATION_FAILURE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Resolve the global configuration database for an actual access, running the
/// one-time legacy migration first when it is pending.
///
/// Boundary conditions (ADR-GCX-02):
/// - `LIBRA_CONFIG_GLOBAL_DB` never migrates — the resolution is already final.
/// - A successful (or concurrently completed) migration re-resolves, so the
///   caller receives the new XDG path and never the legacy one.
/// - A failed migration leaves the legacy database authoritative: [`Read`]
///   warns once and continues, [`Write`] returns an actionable error.
///
/// [`Read`]: GlobalConfigAccess::Read
/// [`Write`]: GlobalConfigAccess::Write
pub(crate) async fn resolve_global_config_for_access(
    access: GlobalConfigAccess,
) -> Result<Option<GlobalConfigResolution>, String> {
    let Some(resolution) = global_config_resolution() else {
        return Ok(None);
    };
    if !resolution.migration_pending {
        return Ok(Some(resolution));
    }
    let (Some(legacy), Some(target)) = (
        resolution.legacy_path.as_deref(),
        resolution.new_path.as_deref(),
    ) else {
        return Ok(Some(resolution));
    };

    use global_migration::GlobalConfigMigration;
    let reason = match MIGRATION_FAILURE.get() {
        Some(reason) => reason.clone(),
        None => match global_migration::migrate_legacy_global_config(legacy, target).await {
            GlobalConfigMigration::Migrated | GlobalConfigMigration::AlreadyPresent => {
                // Re-resolve rather than patching the struct: the freshly
                // published file decides the source (`xdg` or `home`) and
                // clears the pending flag through the one resolver
                // (GC-GCX-01).
                return Ok(global_config_resolution().or(Some(resolution)));
            }
            GlobalConfigMigration::NotNeeded => return Ok(Some(resolution)),
            GlobalConfigMigration::Failed(reason) => {
                // The first failure owns the warning; `set` returning `Ok`
                // is exactly "this call is the first one".
                if MIGRATION_FAILURE.set(reason.clone()).is_ok() {
                    crate::utils::error::emit_warning(format!(
                        "could not move the global configuration to '{}': {reason}; still reading \
                         '{}', which is unchanged. Fix the configuration directory, or set \
                         LIBRA_CONFIG_GLOBAL_DB to choose a database explicitly",
                        target.display(),
                        legacy.display()
                    ));
                }
                reason
            }
        },
    };

    match access {
        // The legacy database is still authoritative and still readable, so a
        // read is correct — it simply happens on the old file for now.
        GlobalConfigAccess::Read => Ok(Some(resolution)),
        GlobalConfigAccess::Write => Err(format!(
            "{} '{}': {reason}; refusing to write so '{}' stays the single source of truth. \
             Fix the configuration directory, or set LIBRA_CONFIG_GLOBAL_DB to choose a \
             database explicitly",
            crate::utils::error::GLOBAL_CONFIG_MIGRATION_FAILURE_MARKER,
            target.display(),
            legacy.display()
        )),
    }
}

/// Active global config path for a read, migrating the legacy database first.
pub(crate) async fn global_config_path_for_read() -> Option<std::path::PathBuf> {
    record_persistent_config_open();
    // An explicit Git override replaces the DB for reads, so skip legacy DB
    // migration while still returning the local DB path for callers such as
    // `ScopedConfig` that need a concrete store location.
    if git_config_global_env_override().is_some() {
        return global_config_path();
    }
    match resolve_global_config_for_access(GlobalConfigAccess::Read).await {
        Ok(resolution) => resolution.map(|resolution| resolution.path),
        // `Read` never fails closed; keep the cascade alive on the active path.
        Err(_) => global_config_path(),
    }
}

/// Active global config path for a write, failing closed on a failed migration.
pub(crate) async fn global_config_path_for_write() -> Result<Option<std::path::PathBuf>, String> {
    Ok(resolve_global_config_for_access(GlobalConfigAccess::Write)
        .await?
        .map(|resolution| resolution.path))
}

fn system_config_path() -> Option<std::path::PathBuf> {
    if git_config_system_disabled() {
        return None;
    }
    if let Some(GitConfigEnvOverride::File(path)) = git_config_system_env_override() {
        return Some(path);
    }
    if let Some(path) = std::env::var_os("LIBRA_CONFIG_SYSTEM_DB") {
        return Some(std::path::PathBuf::from(path));
    }
    Some(crate::storage::config_store::default_system_config_db_path())
}

/// Identity sources resolved for commands that need name/email defaults.
///
/// `config_*` contains the cascaded local/global result for each field, while
/// `env_*` preserves the environment fallback separately so callers like
/// `commit` can still enforce `user.useConfigOnly`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserIdentitySources {
    /// `user.name` from local-then-global config (encrypted values are
    /// transparently decrypted before populating this field).
    pub config_name: Option<String>,
    /// `user.email` from local-then-global config.
    pub config_email: Option<String>,
    /// First non-empty value from the env var list (`GIT_COMMITTER_NAME`,
    /// `GIT_AUTHOR_NAME`, `LIBRA_COMMITTER_NAME`).
    pub env_name: Option<String>,
    /// First non-empty value from the env var list (`GIT_COMMITTER_EMAIL`,
    /// `GIT_AUTHOR_EMAIL`, `EMAIL`, `LIBRA_COMMITTER_EMAIL`).
    pub env_email: Option<String>,
}

/// Which local repository, if any, should participate in config resolution.
///
/// Used as a parameter to [`resolve_env_for_target`] and friends so callers
/// can bypass the implicit "discover from cwd" lookup when needed (tests,
/// `--file path` flags).
#[derive(Debug, Clone, Copy)]
pub enum LocalIdentityTarget<'a> {
    /// Read local config from the current repository discovered from cwd.
    CurrentRepo,
    /// Read local config from an explicit repository database path.
    ExplicitDb(&'a Path),
    /// Skip local scope entirely and only read global/env values.
    None,
}

/// Return the first non-empty environment variable value from `keys`.
///
/// Whitespace-only values are treated as empty so users can clear an env
/// var by setting it to a single space.
pub fn env_first_non_empty(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

/// Read a config value for the given target using local-first, then global.
///
/// Encrypted values are transparently decrypted via the appropriate vault.
/// Returns `Ok(None)` when both local and global are absent or empty.
pub async fn read_cascaded_config_value(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<String>> {
    if let Some(entry) = current_cli_config_override_last_expanded(local_target, key).await?
        && let Some(value) = trim_non_empty_config_value(entry.value)
    {
        return Ok(Some(value));
    }
    if let Some(value) = local_config_value_for_target(local_target, key).await? {
        return Ok(Some(value));
    }
    global_config_value(key).await
}

/// Resolve `core.fileMode` (plan issues/470 FM-03, ADR-FM-04).
///
/// Unix defaults to `true`, every other platform to `false`. The key is read
/// case-insensitively (`core.fileMode` and `core.filemode`), and an invalid
/// value fails closed with the same `CliError::command_usage` mapping as
/// `commit.verbose`: `bad boolean config value '<value>' for 'core.filemode'`.
pub async fn core_file_mode() -> crate::utils::error::CliResult<bool> {
    use crate::utils::error::{CliError, StableErrorCode};

    if let Some(entry) = current_cli_config_override_last("core.fileMode") {
        if entry.is_valueless {
            return Ok(true);
        }
        if let Some(value) = trim_non_empty_config_value(entry.value) {
            return resolve_core_file_mode(Some(&value)).map_err(CliError::command_usage);
        }
    }

    let mut raw = None;
    for key in ["core.fileMode", "core.filemode"] {
        match read_cascaded_config_value(LocalIdentityTarget::CurrentRepo, key).await {
            Ok(Some(value)) => {
                raw = Some(value);
                break;
            }
            Ok(None) => {}
            Err(error) => {
                return Err(
                    CliError::fatal(format!("failed to read core.fileMode: {error}"))
                        .with_stable_code(StableErrorCode::RepoStateInvalid),
                );
            }
        }
    }
    resolve_core_file_mode(raw.as_deref()).map_err(CliError::command_usage)
}

/// Pure core of [`core_file_mode`]: apply Git's boolean parsing to the raw
/// value, defaulting to `true` on Unix and `false` elsewhere. Kept separate so
/// the default/case/invalid cases are unit-testable without a repository.
pub fn resolve_core_file_mode(raw: Option<&str>) -> Result<bool, String> {
    match raw {
        Some(value) => parse_git_bool(value)
            .ok_or_else(|| format!("bad boolean config value '{value}' for 'core.filemode'")),
        None => Ok(cfg!(unix)),
    }
}

/// Platform default for `core.symlinks`: enabled on Unix, disabled on Windows
/// and other non-Unix targets unless explicitly configured.
pub const fn default_core_symlinks() -> bool {
    cfg!(unix)
}

/// Resolve `core.symlinks`, honoring CLI `-c` overrides and repository/global
/// cascading config. Invalid boolean values fail closed.
pub async fn core_symlinks() -> crate::utils::error::CliResult<bool> {
    use crate::utils::error::{CliError, StableErrorCode};

    if let Some(entry) = current_cli_config_override_last("core.symlinks") {
        if entry.is_valueless {
            return Ok(true);
        }
        if let Some(value) = trim_non_empty_config_value(entry.value) {
            return resolve_core_symlinks(Some(&value)).map_err(CliError::command_usage);
        }
    }

    let raw =
        match read_cascaded_config_value(LocalIdentityTarget::CurrentRepo, "core.symlinks").await {
            Ok(value) => value,
            Err(error) => {
                return Err(
                    CliError::fatal(format!("failed to read core.symlinks: {error}"))
                        .with_stable_code(StableErrorCode::RepoStateInvalid),
                );
            }
        };
    resolve_core_symlinks(raw.as_deref()).map_err(CliError::command_usage)
}

/// Like [`core_file_mode`], except unreadable outer global/system config stores
/// are skipped while `-c` overrides and local repository config remain strict.
pub async fn core_file_mode_tolerant_outer() -> crate::utils::error::CliResult<bool> {
    use crate::utils::error::{CliError, StableErrorCode};

    if let Some(entry) = current_cli_config_override_last("core.fileMode") {
        if entry.is_valueless {
            return Ok(true);
        }
        if let Some(value) = trim_non_empty_config_value(entry.value) {
            return resolve_core_file_mode(Some(&value)).map_err(CliError::command_usage);
        }
    }

    let raw = match read_cascaded_config_value_tolerant_outer(
        LocalIdentityTarget::CurrentRepo,
        "core.fileMode",
    )
    .await
    {
        Ok(value) => value,
        Err(error) => {
            return Err(
                CliError::fatal(format!("failed to read core.fileMode: {error}"))
                    .with_stable_code(StableErrorCode::RepoStateInvalid),
            );
        }
    };
    resolve_core_file_mode(raw.as_deref()).map_err(CliError::command_usage)
}

/// Like [`core_symlinks`], except unreadable outer global/system config stores
/// are skipped while `-c` overrides and local repository config remain strict.
pub async fn core_symlinks_tolerant_outer() -> crate::utils::error::CliResult<bool> {
    use crate::utils::error::{CliError, StableErrorCode};

    if let Some(entry) = current_cli_config_override_last("core.symlinks") {
        if entry.is_valueless {
            return Ok(true);
        }
        if let Some(value) = trim_non_empty_config_value(entry.value) {
            return resolve_core_symlinks(Some(&value)).map_err(CliError::command_usage);
        }
    }

    let raw = match read_cascaded_config_value_tolerant_outer(
        LocalIdentityTarget::CurrentRepo,
        "core.symlinks",
    )
    .await
    {
        Ok(value) => value,
        Err(error) => {
            return Err(
                CliError::fatal(format!("failed to read core.symlinks: {error}"))
                    .with_stable_code(StableErrorCode::RepoStateInvalid),
            );
        }
    };
    resolve_core_symlinks(raw.as_deref()).map_err(CliError::command_usage)
}

/// Pure core of [`core_symlinks`], separated for unit testing without a
/// repository.
pub fn resolve_core_symlinks(raw: Option<&str>) -> Result<bool, String> {
    match raw {
        Some(value) => parse_git_bool(value)
            .ok_or_else(|| format!("bad boolean config value '{value}' for 'core.symlinks'")),
        None => Ok(default_core_symlinks()),
    }
}

/// Platform default for `core.protectNTFS`: enabled on Windows and disabled on
/// other platforms unless explicitly configured.
pub const fn default_core_protect_ntfs() -> bool {
    cfg!(windows)
}

/// Resolve `core.protectNTFS`, honoring CLI `-c` overrides and repository/global
/// cascading config. Invalid boolean values fail closed.
pub async fn core_protect_ntfs() -> crate::utils::error::CliResult<bool> {
    use crate::utils::error::{CliError, StableErrorCode};

    if let Some(entry) = current_cli_config_override_last("core.protectNTFS") {
        if entry.is_valueless {
            return Ok(true);
        }
        if let Some(value) = trim_non_empty_config_value(entry.value) {
            return resolve_core_protect_ntfs(Some(&value)).map_err(CliError::command_usage);
        }
    }

    let raw = match read_cascaded_config_value(LocalIdentityTarget::CurrentRepo, "core.protectNTFS")
        .await
    {
        Ok(value) => value,
        Err(error) => {
            return Err(
                CliError::fatal(format!("failed to read core.protectNTFS: {error}"))
                    .with_stable_code(StableErrorCode::RepoStateInvalid),
            );
        }
    };
    resolve_core_protect_ntfs(raw.as_deref()).map_err(CliError::command_usage)
}

/// Pure core of [`core_protect_ntfs`], separated for unit testing without a
/// repository. The config helpers match section and variable names
/// case-insensitively, so `core.protectntfs` and `core.protectNTFS` are
/// equivalent.
pub fn resolve_core_protect_ntfs(raw: Option<&str>) -> Result<bool, String> {
    match raw {
        Some(value) => parse_git_bool(value)
            .ok_or_else(|| format!("bad boolean config value '{value}' for 'core.protectntfs'")),
        None => Ok(default_core_protect_ntfs()),
    }
}

/// Platform default for `core.longpaths`: disabled so Windows rejects paths at
/// `MAX_PATH` unless the user explicitly opts in.
pub const fn default_core_longpaths() -> bool {
    false
}

/// Resolve `core.longpaths`, honoring CLI `-c` overrides and repository/global
/// cascading config. Invalid boolean values fail closed.
pub async fn core_longpaths() -> crate::utils::error::CliResult<bool> {
    use crate::utils::error::{CliError, StableErrorCode};

    if let Some(entry) = current_cli_config_override_last("core.longpaths") {
        if entry.is_valueless {
            return Ok(true);
        }
        if let Some(value) = trim_non_empty_config_value(entry.value) {
            return resolve_core_longpaths(Some(&value)).map_err(CliError::command_usage);
        }
    }

    let raw = match read_cascaded_config_value(LocalIdentityTarget::CurrentRepo, "core.longpaths")
        .await
    {
        Ok(value) => value,
        Err(error) => {
            return Err(
                CliError::fatal(format!("failed to read core.longpaths: {error}"))
                    .with_stable_code(StableErrorCode::RepoStateInvalid),
            );
        }
    };
    resolve_core_longpaths(raw.as_deref()).map_err(CliError::command_usage)
}

/// Pure core of [`core_longpaths`], separated for unit testing without a
/// repository.
pub fn resolve_core_longpaths(raw: Option<&str>) -> Result<bool, String> {
    match raw {
        Some(value) => parse_git_bool(value)
            .ok_or_else(|| format!("bad boolean config value '{value}' for 'core.longpaths'")),
        None => Ok(default_core_longpaths()),
    }
}

/// Parse a Git-compatible boolean config value (`git_config_bool` semantics):
/// `true`/`yes`/`on` (case-insensitive) and any non-zero integer — with an
/// optional `k`/`m`/`g` unit suffix, as Git's int parser accepts — are true;
/// `false`/`no`/`off` and `0` (or `0k` …) are false. Returns `None` for
/// anything else, INCLUDING the empty string: the strict-cascade config
/// family (plan-20260708 P1-05) deliberately rejects present-but-empty
/// values instead of adopting Git's implicit-bool reading of them.
pub fn parse_git_config_bool(value: &str) -> Option<bool> {
    if is_valueless_config_raw(value) {
        return Some(true);
    }
    let normalized = value.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "true" | "yes" | "on" => return Some(true),
        "false" | "no" | "off" => return Some(false),
        _ => {}
    }
    parse_git_config_int(&normalized).map(|number| number != 0)
}

/// Parse a Git-compatible integer config value: an optional sign, digits, and
/// an optional `k`/`m`/`g` unit suffix (×1024 steps). `None` on anything else
/// or on overflow. Expects pre-trimmed, pre-lowercased input.
pub fn parse_git_config_int(value: &str) -> Option<i64> {
    let (digits, multiplier) = match value.as_bytes().last()? {
        b'k' => (&value[..value.len() - 1], 1024i64),
        b'm' => (&value[..value.len() - 1], 1024i64 * 1024),
        b'g' => (&value[..value.len() - 1], 1024i64 * 1024 * 1024),
        _ => (value, 1),
    };
    digits.parse::<i64>().ok()?.checked_mul(multiplier)
}

tokio::task_local! {
    static USE_STANDALONE_REPO_READER: bool;
}

fn use_standalone_repo_reader() -> bool {
    USE_STANDALONE_REPO_READER
        .try_with(|flag| *flag)
        .unwrap_or(false)
}

/// Like [`read_cascaded_config_value_strict`], but opens a fresh standalone
/// read-only repository connection instead of borrowing the process-wide cached
/// pool. Use from helper threads spawned inside synchronous callers that may be
/// invoked from a single-threaded Tokio runtime.
pub async fn read_cascaded_config_value_strict_standalone(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<String>> {
    USE_STANDALONE_REPO_READER
        .scope(true, read_cascaded_config_value_strict(local_target, key))
        .await
}

/// Read a Git-compatible default value across all config scopes.
///
/// Unlike [`read_cascaded_config_value`], this helper preserves a present empty
/// value so callers can reject it as invalid, decrypts encrypted local/global
/// values, includes the system scope, matches section and variable names
/// case-insensitively (while preserving subsection case), and falls back to the
/// legacy `config` table. System-scope read failures are intentionally skipped,
/// matching the system-config contract documented by `libra config`.
pub async fn read_cascaded_config_value_strict(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<String>> {
    read_cascaded_config_value_inner(local_target, key, false).await
}

/// Like [`read_cascaded_config_value_strict`], except unreadable outer
/// global/system config stores are skipped instead of failing the command,
/// while `-c` overrides/includes and the local repository config store remain
/// strictly fail-closed.
pub async fn read_cascaded_config_value_tolerant_outer(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<String>> {
    read_cascaded_config_value_inner(local_target, key, true).await
}
/// Like [`read_cascaded_config_value_tolerant_outer`], but opens a fresh
/// standalone read-only repository connection instead of borrowing the
/// process-wide cached pool. Use from helper threads spawned inside synchronous
/// callers that may be invoked from a single-threaded Tokio runtime.
pub async fn read_cascaded_config_value_tolerant_outer_standalone(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<String>> {
    USE_STANDALONE_REPO_READER
        .scope(
            true,
            read_cascaded_config_value_tolerant_outer(local_target, key),
        )
        .await
}

async fn read_cascaded_config_value_inner(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
    skip_unreadable_outer: bool,
) -> Result<Option<String>> {
    if let Some(entry) = current_cli_config_override_last_expanded(local_target, key).await? {
        return Ok(Some(entry.value));
    }

    if let Some(entry) = local_config_entry_for_target_case_insensitive(local_target, key).await? {
        return Ok(Some(
            decrypt_strict_config_entry(entry, StrictConfigScope::Local(local_target)).await?,
        ));
    }

    if let Some(path) = global_config_path_for_read().await {
        match read_config_entry_from_db_path_case_insensitive(
            &path,
            key,
            DatabaseRole::GlobalConfig,
        )
        .await
        {
            Ok(Some(entry)) => {
                return Ok(Some(
                    decrypt_strict_config_entry(entry, StrictConfigScope::Global).await?,
                ));
            }
            Ok(None) => {}
            Err(error) if skip_unreadable_outer => {
                tracing::debug!(
                    key,
                    path = %path.display(),
                    error = %format!("{error:#}"),
                    "skipping unreadable outer global config scope"
                );
            }
            Err(error) => skip_global_scope_if_schema_future(&path, error).await?,
        }
    }

    if let Some(path) = system_config_path() {
        match read_config_entry_from_db_path_case_insensitive(
            &path,
            key,
            DatabaseRole::SystemConfig,
        )
        .await
        {
            Ok(Some(entry)) => {
                match decrypt_strict_config_entry(entry, StrictConfigScope::System).await {
                    Ok(value) => return Ok(Some(value)),
                    Err(error) => {
                        tracing::debug!(
                            key,
                            path = %path.display(),
                            error = %format!("{error:#}"),
                            "skipping unsupported system config default"
                        );
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(
                    key,
                    path = %path.display(),
                    error = %format!("{error:#}"),
                    "skipping unreadable system config scope"
                );
            }
        }
    }

    Ok(None)
}

/// Read a single configuration value across `cli (-c) -> worktree -> local ->
/// global -> system`, failing closed on read, corruption, or decryption errors
/// in every enabled scope (including system).
///
/// Honors `GIT_CONFIG_GLOBAL` and `GIT_CONFIG_SYSTEM` overrides (an explicit
/// INI path, or an empty/null-device value that disables the scope), truthy
/// `GIT_CONFIG_NOSYSTEM` (disabling system scope), and global future-schema
/// skipping.
pub async fn read_cascaded_config_value_fail_closed(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<String>> {
    if let Some(entry) = current_cli_config_override_last_expanded(local_target, key).await? {
        return Ok(Some(entry.value));
    }

    if matches!(local_target, LocalIdentityTarget::CurrentRepo)
        && let Some(worktree_path) =
            crate::internal::scoped_config::ConfigScope::Worktree.get_config_path()
        && let Some(entry) = read_config_entry_from_db_path_case_insensitive(
            &worktree_path,
            key,
            crate::internal::scoped_config::ConfigScope::Worktree.database_role(),
        )
        .await?
    {
        return Ok(Some(
            decrypt_strict_config_entry(entry, StrictConfigScope::Local(local_target)).await?,
        ));
    }

    if let Some(entry) = local_config_entry_for_target_case_insensitive(local_target, key).await? {
        return Ok(Some(
            decrypt_strict_config_entry(entry, StrictConfigScope::Local(local_target)).await?,
        ));
    }

    let global_disabled = git_config_global_disabled();
    if !global_disabled && let Some(path) = global_config_path_without_creation()? {
        match read_config_entry_from_db_path_case_insensitive(
            &path,
            key,
            DatabaseRole::GlobalConfig,
        )
        .await
        {
            Ok(Some(entry)) => {
                return Ok(Some(
                    decrypt_strict_config_entry(entry, StrictConfigScope::Global).await?,
                ));
            }
            Ok(None) => {}
            Err(error) => skip_global_scope_if_schema_future(&path, error).await?,
        }
    }

    let system_disabled = git_config_system_disabled();
    if !system_disabled
        && let Some(path) = system_config_path()
        && let Some(entry) =
            read_config_entry_from_db_path_case_insensitive(&path, key, DatabaseRole::SystemConfig)
                .await?
    {
        return Ok(Some(
            decrypt_strict_config_entry(entry, StrictConfigScope::System).await?,
        ));
    }

    Ok(None)
}

/// Explicit config database paths for fail-closed protocol policy evaluation
/// (ADR-I1048-01).
#[derive(Debug, Clone, Copy)]
pub struct ProtocolPolicyConfigSources<'a> {
    pub local: LocalIdentityTarget<'a>,
    pub global: Option<&'a Path>,
    pub system: Option<&'a Path>,
}

/// Read a single configuration value across `local -> global -> system` with
/// fail-closed error propagation for protocol policy evaluation (ADR-I1048-01).
///
/// Unlike [`read_cascaded_config_value_strict`], this helper never swallows
/// future-schema errors on the global scope or read/decryption errors on the
/// system scope, and path-inspection errors during global-path resolution are
/// propagated instead of being treated as missing config. Missing databases or
/// missing keys still fall through to the next lower scope, and higher scopes
/// short-circuit before lower scopes are inspected.
pub async fn read_protocol_policy_config_value_strict(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<String>> {
    if let Some(entry) = current_cli_config_override_last_expanded(local_target, key).await? {
        return Ok(Some(entry.value));
    }

    if let Some(entry) = local_config_entry_for_target_case_insensitive(local_target, key).await? {
        return Ok(Some(
            decrypt_strict_config_entry(entry, StrictConfigScope::Local(local_target)).await?,
        ));
    }

    if let Some(path) = global_config_path_without_creation()?
        && let Some(entry) =
            read_config_entry_from_db_path_case_insensitive(&path, key, DatabaseRole::GlobalConfig)
                .await?
    {
        return Ok(Some(
            decrypt_strict_config_entry(entry, StrictConfigScope::Global).await?,
        ));
    }

    if let Some(path) = system_config_path()
        && let Some(entry) =
            read_config_entry_from_db_path_case_insensitive(&path, key, DatabaseRole::SystemConfig)
                .await?
    {
        return Ok(Some(
            decrypt_strict_config_entry(entry, StrictConfigScope::System).await?,
        ));
    }

    Ok(None)
}

/// Same fail-closed `local -> global -> system` cascade as
/// [`read_protocol_policy_config_value_strict`], taking explicit database paths
/// so callers and tests never mutate process environment variables.
pub async fn read_protocol_policy_config_value_strict_from_sources(
    sources: ProtocolPolicyConfigSources<'_>,
    key: &str,
) -> Result<Option<String>> {
    if let Some(entry) = current_cli_config_override_last_expanded(sources.local, key).await? {
        return Ok(Some(entry.value));
    }

    if let Some(entry) = local_config_entry_for_target_case_insensitive(sources.local, key).await? {
        return Ok(Some(
            decrypt_strict_config_entry(entry, StrictConfigScope::Local(sources.local)).await?,
        ));
    }

    if let Some(path) = sources.global
        && let Some(entry) =
            read_config_entry_from_db_path_case_insensitive(path, key, DatabaseRole::GlobalConfig)
                .await?
    {
        return Ok(Some(
            decrypt_strict_config_entry(entry, StrictConfigScope::Global).await?,
        ));
    }

    if let Some(path) = sources.system
        && let Some(entry) =
            read_config_entry_from_db_path_case_insensitive(path, key, DatabaseRole::SystemConfig)
                .await?
    {
        return Ok(Some(
            decrypt_strict_config_entry(entry, StrictConfigScope::System).await?,
        ));
    }

    Ok(None)
}

/// Read all Git-compatible values for a multi-value key across all config scopes
/// in Git's evaluation order: system → global → local, preserving write order
/// within each layer.
///
/// Matches section and variable names case-insensitively (preserving subsection
/// case), decrypts encrypted entries, and falls back to the legacy `config`
/// table when `config_kv` has no matches for that key. System-scope read or
/// decryption failures are skipped (matching [`read_cascaded_config_value_strict`]);
/// global and local read failures return an `Err` naming `key` without returning
/// partial values.
pub async fn read_cascaded_config_values_strict(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Vec<String>> {
    let mut values = Vec::new();

    if let Some(path) = system_config_path() {
        match read_config_entries_from_db_path_case_insensitive(
            &path,
            key,
            DatabaseRole::SystemConfig,
        )
        .await
        {
            Ok(entries) => {
                for entry in entries {
                    match decrypt_strict_config_entry(entry, StrictConfigScope::System).await {
                        Ok(value) => values.push(value),
                        Err(error) => {
                            tracing::debug!(
                                key,
                                path = %path.display(),
                                error = %format!("{error:#}"),
                                "skipping unsupported system config value"
                            );
                        }
                    }
                }
            }
            Err(error) => {
                tracing::debug!(
                    key,
                    path = %path.display(),
                    error = %format!("{error:#}"),
                    "skipping unreadable system config scope"
                );
            }
        }
    }

    if let Some(path) = global_config_path_for_read().await {
        match read_config_entries_from_db_path_case_insensitive(
            &path,
            key,
            DatabaseRole::GlobalConfig,
        )
        .await
        {
            Ok(entries) => {
                for entry in entries {
                    values
                        .push(decrypt_strict_config_entry(entry, StrictConfigScope::Global).await?);
                }
            }
            Err(error) => {
                skip_global_scope_if_schema_future(&path, error)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to read global config key '{key}' from '{}'",
                            path.display()
                        )
                    })?;
            }
        }
    }

    let local_entries = local_config_entries_for_target_case_insensitive(local_target, key).await?;
    for entry in local_entries {
        values.push(
            decrypt_strict_config_entry(entry, StrictConfigScope::Local(local_target)).await?,
        );
    }

    for entry in current_cli_config_override_all_expanded(local_target, key).await? {
        values.push(entry.value);
    }

    Ok(values)
}

/// Read all Git-compatible `(key, value)` entries matching any key in `keys`
/// across all config scopes in Git's evaluation order: system → global → local,
/// preserving intra-layer write order across keys (by auto-increment row id).
///
/// Each returned pair carries the matched key from `keys` (section and variable
/// names matched case-insensitively; subsection matched case-sensitively) and
/// its decrypted value. Within a layer, any key with no matches in `config_kv`
/// falls back to the legacy `config` table. System-scope read or decryption
/// failures are skipped (matching [`read_cascaded_config_values_strict`]);
/// global and local read failures return an `Err` without returning partial
/// entries.
pub async fn read_cascaded_config_entries_strict(
    local_target: LocalIdentityTarget<'_>,
    keys: &[&str],
) -> Result<Vec<(String, String)>> {
    let system_path = system_config_path();
    let global_path = global_config_path_for_read().await;
    read_cascaded_config_entries_strict_from_sources(
        local_target,
        global_path.as_deref(),
        system_path.as_deref(),
        keys,
    )
    .await
}

async fn read_cascaded_config_entries_strict_from_sources(
    local_target: LocalIdentityTarget<'_>,
    global_path: Option<&Path>,
    system_path: Option<&Path>,
    keys: &[&str],
) -> Result<Vec<(String, String)>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let keys_label = keys.join(", ");
    let mut result = Vec::new();

    if let Some(path) = system_path {
        match read_config_entries_for_keys_from_db_path_case_insensitive(
            path,
            keys,
            DatabaseRole::SystemConfig,
        )
        .await
        {
            Ok(entries) => {
                for (matched_key, entry) in entries {
                    match decrypt_strict_config_entry(entry, StrictConfigScope::System).await {
                        Ok(value) => result.push((matched_key, value)),
                        Err(error) => {
                            tracing::debug!(
                                key = %matched_key,
                                path = %path.display(),
                                error = %format!("{error:#}"),
                                "skipping unsupported system config value"
                            );
                        }
                    }
                }
            }
            Err(error) => {
                tracing::debug!(
                    keys = %keys_label,
                    path = %path.display(),
                    error = %format!("{error:#}"),
                    "skipping unreadable system config scope"
                );
            }
        }
    }

    if let Some(path) = global_path {
        match read_config_entries_for_keys_from_db_path_case_insensitive(
            path,
            keys,
            DatabaseRole::GlobalConfig,
        )
        .await
        {
            Ok(entries) => {
                for (matched_key, entry) in entries {
                    let value =
                        decrypt_strict_config_entry(entry, StrictConfigScope::Global).await?;
                    result.push((matched_key, value));
                }
            }
            Err(error) => {
                skip_global_scope_if_schema_future(path, error)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to read global config keys '{keys_label}' from '{}'",
                            path.display()
                        )
                    })?;
            }
        }
    }

    let local_entries =
        local_config_entries_for_keys_for_target_case_insensitive(local_target, keys).await?;
    for (matched_key, entry) in local_entries {
        let value =
            decrypt_strict_config_entry(entry, StrictConfigScope::Local(local_target)).await?;
        result.push((matched_key, value));
    }

    for entry in current_cli_config_entries_expanded(local_target).await? {
        if let Some(&matched_key) = keys
            .iter()
            .find(|&&requested| entry.identity.matches_key(requested))
        {
            result.push((matched_key.to_string(), entry.value));
        }
    }

    Ok(result)
}

/// Configuration scope reported by [`read_cascaded_config_values_fail_closed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailClosedConfigScope {
    System,
    Global,
    Local,
}

impl FailClosedConfigScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Global => "global",
            Self::Local => "local",
        }
    }
}

/// Error from a fail-closed cascaded configuration read, carrying the failing
/// scope (`system`, `global`, or `local`) and underlying detail.
#[derive(Debug, thiserror::Error)]
#[error("failed to read {scope} config: {source}", scope = scope.as_str())]
pub struct FailClosedConfigReadError {
    pub scope: FailClosedConfigScope,
    #[source]
    pub source: anyhow::Error,
}

/// Read all Git-compatible values for `keys` across `system -> global -> local`
/// in strict fail-closed mode (ADR-RL-06 / RL-08).
///
/// Unlike [`read_cascaded_config_values_strict`] and
/// [`read_cascaded_config_entries_strict`], this helper NEVER skips unreadable
/// system/global config databases or global/system databases with a newer
/// schema. Missing config database files are treated as empty; any existing
/// database that cannot be inspected, opened, schema-validated, queried, or
/// decrypted fails closed with the owning [`FailClosedConfigScope`].
///
/// Ordering: scopes are evaluated `system -> global -> local`. Within each
/// scope, keys are emitted in `keys` slice order (e.g. `transfer.hideRefs`
/// before `<section>.hideRefs`), preserving stored write order within each key
/// and matching Git section/variable names case-insensitively (while keeping
/// subsection matching case-sensitive).
pub async fn read_cascaded_config_values_fail_closed(
    local_target: LocalIdentityTarget<'_>,
    keys: &[&str],
) -> std::result::Result<Vec<(String, FailClosedConfigScope)>, FailClosedConfigReadError> {
    let system_path = system_config_path();
    let global_path =
        global_config_path_without_creation().map_err(|source| FailClosedConfigReadError {
            scope: FailClosedConfigScope::Global,
            source,
        })?;
    read_cascaded_config_values_fail_closed_from_sources(
        ProtocolPolicyConfigSources {
            local: local_target,
            global: global_path.as_deref(),
            system: system_path.as_deref(),
        },
        keys,
    )
    .await
}

/// Path-parameterized core of [`read_cascaded_config_values_fail_closed`] so
/// tests can exercise every scope/failure mode without mutating process env.
pub async fn read_cascaded_config_values_fail_closed_from_sources(
    sources: ProtocolPolicyConfigSources<'_>,
    keys: &[&str],
) -> std::result::Result<Vec<(String, FailClosedConfigScope)>, FailClosedConfigReadError> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut values = Vec::new();

    if let Some(path) = sources.system {
        for &key in keys {
            let entries = read_config_entries_from_db_path_case_insensitive(
                path,
                key,
                DatabaseRole::SystemConfig,
            )
            .await
            .map_err(|source| FailClosedConfigReadError {
                scope: FailClosedConfigScope::System,
                source,
            })?;
            for entry in entries {
                let value = decrypt_strict_config_entry(entry, StrictConfigScope::System)
                    .await
                    .map_err(|source| FailClosedConfigReadError {
                        scope: FailClosedConfigScope::System,
                        source,
                    })?;
                values.push((value, FailClosedConfigScope::System));
            }
        }
    }

    if let Some(path) = sources.global {
        for &key in keys {
            let entries = read_config_entries_from_db_path_case_insensitive(
                path,
                key,
                DatabaseRole::GlobalConfig,
            )
            .await
            .map_err(|source| FailClosedConfigReadError {
                scope: FailClosedConfigScope::Global,
                source,
            })?;
            for entry in entries {
                let value = decrypt_strict_config_entry(entry, StrictConfigScope::Global)
                    .await
                    .map_err(|source| FailClosedConfigReadError {
                        scope: FailClosedConfigScope::Global,
                        source,
                    })?;
                values.push((value, FailClosedConfigScope::Global));
            }
        }
    }

    for &key in keys {
        let local_entries = local_config_entries_for_target_case_insensitive(sources.local, key)
            .await
            .map_err(|source| FailClosedConfigReadError {
                scope: FailClosedConfigScope::Local,
                source,
            })?;
        for entry in local_entries {
            let value = decrypt_strict_config_entry(entry, StrictConfigScope::Local(sources.local))
                .await
                .map_err(|source| FailClosedConfigReadError {
                    scope: FailClosedConfigScope::Local,
                    source,
                })?;
            values.push((value, FailClosedConfigScope::Local));
        }
    }

    let cli_entries = current_cli_config_entries_expanded(sources.local)
        .await
        .map_err(|source| FailClosedConfigReadError {
            scope: FailClosedConfigScope::Local,
            source,
        })?;
    for entry in cli_entries {
        if keys
            .iter()
            .any(|&requested| entry.identity.matches_key(requested))
        {
            values.push((entry.value, FailClosedConfigScope::Local));
        }
    }

    Ok(values)
}

/// Read the names of all configuration keys under `prefix` through the strict
/// local → global → system cascade, without exposing their values.
///
/// This is for feature gates that must reject an unsupported configuration
/// namespace rather than silently ignore a setting. Section and variable names
/// are compared case-insensitively, as in Git configuration; subsection text
/// remains part of the returned key so the caller can apply its own policy.
pub async fn read_cascaded_config_keys_by_prefix_strict(
    local_target: LocalIdentityTarget<'_>,
    prefix: &str,
) -> Result<BTreeSet<String>> {
    let mut keys = BTreeSet::new();
    let local_path = match local_target {
        LocalIdentityTarget::CurrentRepo => match current_repo_storage_dir() {
            Ok(storage) => Some(storage.join(DATABASE)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).context("failed to resolve current repository storage");
            }
        },
        LocalIdentityTarget::ExplicitDb(path) => Some(path.to_path_buf()),
        LocalIdentityTarget::None => None,
    };
    if let Some(path) = local_path {
        keys.extend(
            read_config_keys_by_prefix_from_db_path(&path, prefix, DatabaseRole::Repository)
                .await?,
        );
    }

    if let Some(path) = global_config_path_for_read().await {
        match read_config_keys_by_prefix_from_db_path(&path, prefix, DatabaseRole::GlobalConfig)
            .await
        {
            Ok(scope_keys) => keys.extend(scope_keys),
            Err(error) => skip_global_scope_if_schema_future(&path, error).await?,
        }
    }

    if let Some(path) = system_config_path() {
        match read_config_keys_by_prefix_from_db_path(&path, prefix, DatabaseRole::SystemConfig)
            .await
        {
            Ok(scope_keys) => keys.extend(scope_keys),
            Err(error) => {
                tracing::debug!(
                    prefix,
                    path = %path.display(),
                    error = %format!("{error:#}"),
                    "skipping unreadable system config namespace"
                );
            }
        }
    }

    for entry in current_cli_config_entries_expanded(local_target).await? {
        if config_key_has_prefix(&entry.raw_key, prefix) {
            keys.insert(entry.raw_key);
        }
    }

    Ok(keys)
}

async fn read_config_keys_by_prefix_from_db_path(
    db_path: &Path,
    prefix: &str,
    role: DatabaseRole,
) -> Result<BTreeSet<String>> {
    if let Some(entries) = read_git_config_env_entries_for_db_path(db_path, role).await? {
        return Ok(entries
            .into_iter()
            .filter(|entry| config_key_has_prefix(&entry.key, prefix))
            .map(|entry| entry.key)
            .collect());
    }
    match detect_config_backend_for_db_path(db_path, role) {
        crate::storage::StorageBackendKind::Redb => {
            let Some(store) = open_redb_config_store_for_db_path(db_path, role).await? else {
                return Ok(BTreeSet::new());
            };
            let mut keys = BTreeSet::new();
            for row in ConfigKv::list_all_with_store(store.as_ref())
                .await
                .with_context(|| {
                    format!("failed to query config keys in '{}'", db_path.display())
                })?
            {
                if config_key_has_prefix(&row.key, prefix) {
                    keys.insert(row.key);
                }
            }
            for row in store.list_legacy_entries().await.with_context(|| {
                format!(
                    "failed to query legacy config keys in '{}'",
                    db_path.display()
                )
            })? {
                let key = match row.name {
                    Some(name) => format!("{}.{}.{}", row.configuration, name, row.key),
                    None => format!("{}.{}", row.configuration, row.key),
                };
                if config_key_has_prefix(&key, prefix) {
                    keys.insert(key);
                }
            }
            Ok(keys)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let exists = db_path.try_exists().with_context(|| {
                format!("failed to inspect config database '{}'", db_path.display())
            })?;
            if !exists {
                return Ok(BTreeSet::new());
            }

            let conn = open_scoped_config_reader(db_path, role)
                .await
                .with_context(|| {
                    format!("failed to open config database '{}'", db_path.display())
                })?;
            let mut keys = BTreeSet::new();
            if scoped_config_has_kv(&conn, role).await? {
                for row in config_kv::Entity::find()
                    .order_by_asc(config_kv::Column::Key)
                    .all(&conn)
                    .await
                    .with_context(|| {
                        format!("failed to query config keys in '{}'", db_path.display())
                    })?
                {
                    if config_key_has_prefix(&row.key, prefix) {
                        keys.insert(row.key);
                    }
                }
            }

            if crate::internal::db::sqlite_schema_contains(&conn, "table", "config").await? {
                for row in config::Entity::find()
                    .order_by_asc(config::Column::Id)
                    .all(&conn)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to query legacy config keys in '{}'",
                            db_path.display()
                        )
                    })?
                {
                    let key = match row.name {
                        Some(name) => format!("{}.{}.{}", row.configuration, name, row.key),
                        None => format!("{}.{}", row.configuration, row.key),
                    };
                    if config_key_has_prefix(&key, prefix) {
                        keys.insert(key);
                    }
                }
            }

            Ok(keys)
        }
    }
}

fn config_key_has_prefix(key: &str, prefix: &str) -> bool {
    key.get(..prefix.len())
        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix))
}

/// Read every `section.<subsection>.<variable>` value through the strict
/// local → global → system cascade.
///
/// Subsection names remain case-sensitive, while the section and variable
/// follow Git's case-insensitive matching rules. The highest-priority scope
/// wins independently for each subsection. This is intentionally a snapshot:
/// callers that dispatch per path can resolve arbitrary subsection names
/// without rescanning config databases on the hot path.
pub async fn read_cascaded_subsection_values_strict(
    local_target: LocalIdentityTarget<'_>,
    section: &str,
    variable: &str,
) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();

    for entry in current_cli_config_entries_expanded(local_target).await? {
        if let Some(subsection) = entry.identity.subsection()
            && entry.identity.section().eq_ignore_ascii_case(section)
            && entry.identity.variable().eq_ignore_ascii_case(variable)
        {
            values.insert(subsection.to_string(), entry.value);
        }
    }

    let local_path = match local_target {
        LocalIdentityTarget::CurrentRepo => match current_repo_storage_dir() {
            Ok(storage) => Some(storage.join(DATABASE)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).context("failed to resolve current repository storage");
            }
        },
        LocalIdentityTarget::ExplicitDb(path) => Some(path.to_path_buf()),
        LocalIdentityTarget::None => None,
    };
    if let Some(path) = local_path {
        for (subsection, entry) in
            read_subsection_entries_from_db_path(&path, section, variable, DatabaseRole::Repository)
                .await?
        {
            if values.contains_key(&subsection) {
                continue;
            }
            let value =
                decrypt_strict_config_entry(entry, StrictConfigScope::Local(local_target)).await?;
            values.insert(subsection, value);
        }
    }

    if let Some(path) = global_config_path_for_read().await {
        match read_subsection_entries_from_db_path(
            &path,
            section,
            variable,
            DatabaseRole::GlobalConfig,
        )
        .await
        {
            Ok(entries) => {
                for (subsection, entry) in entries {
                    if values.contains_key(&subsection) {
                        continue;
                    }
                    let value =
                        decrypt_strict_config_entry(entry, StrictConfigScope::Global).await?;
                    values.insert(subsection, value);
                }
            }
            Err(error) => skip_global_scope_if_schema_future(&path, error).await?,
        }
    }

    if let Some(path) = system_config_path() {
        match read_subsection_entries_from_db_path(
            &path,
            section,
            variable,
            DatabaseRole::SystemConfig,
        )
        .await
        {
            Ok(entries) => {
                for (subsection, entry) in entries {
                    if values.contains_key(&subsection) {
                        continue;
                    }
                    match decrypt_strict_config_entry(entry, StrictConfigScope::System).await {
                        Ok(value) => {
                            values.insert(subsection, value);
                        }
                        Err(error) => {
                            tracing::debug!(
                                section,
                                variable,
                                path = %path.display(),
                                error = %format!("{error:#}"),
                                "skipping unsupported system subsection config"
                            );
                        }
                    }
                }
            }
            Err(error) => {
                tracing::debug!(
                    section,
                    variable,
                    path = %path.display(),
                    error = %format!("{error:#}"),
                    "skipping unreadable system subsection config"
                );
            }
        }
    }

    Ok(values)
}

enum StrictConfigScope<'a> {
    Local(LocalIdentityTarget<'a>),
    Global,
    System,
}

async fn read_subsection_entries_from_db_path(
    db_path: &Path,
    section: &str,
    variable: &str,
    role: DatabaseRole,
) -> Result<Vec<(String, ConfigKvEntry)>> {
    if let Some(entries) = read_git_config_env_entries_for_db_path(db_path, role).await? {
        let mut seen = HashSet::new();
        let mut matched = Vec::new();
        for entry in entries.into_iter().rev() {
            let Some((stored_section, Some(subsection), stored_variable)) =
                split_git_config_key(&entry.key)
            else {
                continue;
            };
            if stored_section.eq_ignore_ascii_case(section)
                && stored_variable.eq_ignore_ascii_case(variable)
                && seen.insert(subsection.to_string())
            {
                matched.push((subsection.to_string(), entry));
            }
        }
        return Ok(matched);
    }
    match detect_config_backend_for_db_path(db_path, role) {
        crate::storage::StorageBackendKind::Redb => {
            let Some(store) = open_redb_config_store_for_db_path(db_path, role).await? else {
                return Ok(Vec::new());
            };
            let rows = ConfigKv::list_all_with_store(store.as_ref())
                .await
                .with_context(|| {
                    format!(
                        "failed to query {section}.*.{variable} from config database '{}'",
                        db_path.display()
                    )
                })?;
            let mut seen = HashSet::new();
            let mut entries = Vec::new();
            for row in rows.into_iter().rev() {
                let Some((stored_section, Some(subsection), stored_variable)) =
                    split_git_config_key(&row.key)
                else {
                    continue;
                };
                if stored_section.eq_ignore_ascii_case(section)
                    && stored_variable.eq_ignore_ascii_case(variable)
                    && seen.insert(subsection.to_string())
                {
                    entries.push((subsection.to_string(), row));
                }
            }
            let legacy_rows = store.list_legacy_entries().await.with_context(|| {
                format!(
                    "failed to query legacy {section}.*.{variable} config from database '{}'",
                    db_path.display()
                )
            })?;
            for row in legacy_rows.into_iter().rev() {
                let Some(subsection) = row.name else {
                    continue;
                };
                if row.configuration.eq_ignore_ascii_case(section)
                    && row.key.eq_ignore_ascii_case(variable)
                    && seen.insert(subsection.clone())
                {
                    entries.push((
                        subsection.clone(),
                        ConfigKvEntry {
                            key: format!("{section}.{subsection}.{variable}"),
                            value: row.value,
                            encrypted: false,
                        },
                    ));
                }
            }
            Ok(entries)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let exists = db_path.try_exists().with_context(|| {
                format!("failed to inspect config database '{}'", db_path.display())
            })?;
            if !exists {
                return Ok(Vec::new());
            }

            let conn = open_scoped_config_reader(db_path, role)
                .await
                .with_context(|| {
                    format!("failed to open config database '{}'", db_path.display())
                })?;
            let rows = if scoped_config_has_kv(&conn, role).await? {
                config_kv::Entity::find()
                    .order_by_desc(config_kv::Column::Id)
                    .all(&conn)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to query {section}.*.{variable} from config database '{}'",
                            db_path.display()
                        )
                    })?
            } else {
                Vec::new()
            };
            let mut seen = HashSet::new();
            let mut entries = Vec::new();
            for row in &rows {
                let Some((stored_section, Some(subsection), stored_variable)) =
                    split_git_config_key(&row.key)
                else {
                    continue;
                };
                if stored_section.eq_ignore_ascii_case(section)
                    && stored_variable.eq_ignore_ascii_case(variable)
                    && seen.insert(subsection.to_string())
                {
                    entries.push((subsection.to_string(), ConfigKvEntry::from_model(row)));
                }
            }

            let has_legacy_table =
                crate::internal::db::sqlite_schema_contains(&conn, "table", "config")
                    .await
                    .with_context(|| {
                        format!(
                            "failed to inspect legacy config schema in database '{}'",
                            db_path.display()
                        )
                    })?;
            if has_legacy_table {
                let legacy_rows = config::Entity::find()
                    .order_by_desc(config::Column::Id)
                    .all(&conn)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to query legacy {section}.*.{variable} config from database '{}'",
                            db_path.display()
                        )
                    })?;
                for row in legacy_rows {
                    let Some(subsection) = row.name else {
                        continue;
                    };
                    if row.configuration.eq_ignore_ascii_case(section)
                        && row.key.eq_ignore_ascii_case(variable)
                        && seen.insert(subsection.clone())
                    {
                        entries.push((
                            subsection.clone(),
                            ConfigKvEntry {
                                key: format!("{section}.{subsection}.{variable}"),
                                value: row.value,
                                encrypted: false,
                            },
                        ));
                    }
                }
            }
            Ok(entries)
        }
    }
}

async fn decrypt_strict_config_entry(
    entry: ConfigKvEntry,
    scope: StrictConfigScope<'_>,
) -> Result<String> {
    if !entry.encrypted {
        return Ok(entry.value);
    }

    match scope {
        StrictConfigScope::Local(local_target) => {
            decrypt_value_for_local_target(&entry.value, local_target)
                .await
                .context("failed to decrypt encrypted local config default")
        }
        StrictConfigScope::Global => decrypt_value(&entry.value, "global")
            .await
            .context("failed to decrypt encrypted global config default"),
        StrictConfigScope::System => {
            Err(anyhow!("encrypted system config defaults are unsupported"))
        }
    }
}

/// Read a config value for the given target using local-first, then global, and
/// decrypt encrypted entries with the matching vault.
///
/// Use this for non-env config keys whose names still trigger sensitive-key
/// encryption, for example credential/profile selectors that are stored through
/// `libra config set`.
pub async fn read_cascaded_config_value_decrypted(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<String>> {
    if let Some(entry) = current_cli_config_override_last(key)
        && let Some(value) = trim_non_empty_config_value(entry.value)
    {
        return Ok(Some(value));
    }
    if let Some(value) = local_config_decrypted_value_for_target(local_target, key).await? {
        return Ok(Some(value));
    }
    global_config_decrypted_value(key).await
}

async fn local_config_decrypted_value_for_target(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<String>> {
    let Some(entry) = local_config_entry_for_target(local_target, key).await? else {
        return Ok(None);
    };

    let value = if entry.encrypted {
        decrypt_value_for_local_target(&entry.value, local_target)
            .await
            .context(format!("failed to decrypt {key} from local config"))?
    } else {
        entry.value
    };
    Ok(trim_non_empty_config_value(value))
}

async fn global_config_decrypted_value(key: &str) -> Result<Option<String>> {
    let Some(db_path) = global_config_path_for_read().await else {
        return Ok(None);
    };
    if !db_path.exists() {
        return Ok(None);
    }

    let Some(entry) =
        read_config_entry_from_db_path(&db_path, key, DatabaseRole::GlobalConfig).await?
    else {
        return Ok(None);
    };
    let value = if entry.encrypted {
        decrypt_value(&entry.value, "global")
            .await
            .context(format!("failed to decrypt {key} from global config"))?
    } else {
        entry.value
    };
    Ok(trim_non_empty_config_value(value))
}

fn trim_non_empty_config_value(value: String) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Resolve user identity values from config and environment while preserving
/// the source boundary between the two.
///
/// The returned [`UserIdentitySources`] keeps config-derived and env-derived
/// values in separate fields so callers (notably `libra commit`) can apply
/// `user.useConfigOnly` semantics — refusing to fall back to env vars when
/// the user has explicitly opted into config-only identity.
///
/// Failures while reading the config DB (missing file, stale schema, locked
/// SQLite) are downgraded to `tracing::warn!` + `None` rather than hard
/// errors. Identity is auxiliary at vault-init time (the caller falls back
/// to env vars or hard-coded defaults), and at `commit` time the missing
/// value still surfaces as a clear `IdentityMissing` error — so a corrupted
/// `~/.libra/config.db` no longer blocks `libra init` / `libra clone`.
pub async fn resolve_user_identity_sources(
    local_target: LocalIdentityTarget<'_>,
) -> Result<UserIdentitySources> {
    Ok(UserIdentitySources {
        config_name: read_identity_field_with_warning(local_target, "user.name").await,
        config_email: read_identity_field_with_warning(local_target, "user.email").await,
        env_name: env_first_non_empty(&[
            "GIT_COMMITTER_NAME",
            "GIT_AUTHOR_NAME",
            "LIBRA_COMMITTER_NAME",
        ]),
        env_email: env_first_non_empty(&[
            "GIT_COMMITTER_EMAIL",
            "GIT_AUTHOR_EMAIL",
            "EMAIL",
            "LIBRA_COMMITTER_EMAIL",
        ]),
    })
}

async fn read_identity_field_with_warning(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Option<String> {
    match read_cascaded_config_value(local_target, key).await {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(
                key = key,
                error = %format!("{error:#}"),
                "failed to read identity field from config; treating as unset"
            );
            None
        }
    }
}

/// Read a `vault.env.*` entry from the local target, decrypting if needed.
///
/// Boundary condition: encrypted entries with no available unseal key
/// produce `Err`. A missing row produces `Ok(None)`.
async fn local_env_value_for_target(
    local_target: LocalIdentityTarget<'_>,
    vault_key: &str,
) -> Result<Option<String>> {
    let Some(entry) = local_config_entry_for_target(local_target, vault_key).await? else {
        return Ok(None);
    };

    if entry.encrypted {
        let plaintext = decrypt_value_for_local_target(&entry.value, local_target)
            .await
            .context(format!("failed to decrypt {vault_key}"))?;
        return Ok(Some(plaintext));
    }

    Ok(Some(entry.value))
}

fn current_repo_storage_dir() -> std::io::Result<std::path::PathBuf> {
    if let Some(scope) = crate::internal::worktree_scope::WorktreeScope::request_scope() {
        return Ok(scope.storage);
    }
    try_get_storage_path(None)
}

/// Resolve the storage path for the given local target and read a single key.
///
/// Returns `Ok(None)` when the target's `.libra/libra.db` does not exist
/// (pre-init repos) or [`LocalIdentityTarget::None`] is selected.
async fn local_config_entry_for_target(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<ConfigKvEntry>> {
    match local_target {
        LocalIdentityTarget::CurrentRepo => {
            let storage = match current_repo_storage_dir() {
                Ok(storage) => storage,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(error).context("failed to resolve current repository storage");
                }
            };
            let db_path = storage.join(crate::utils::util::DATABASE);
            read_config_entry_from_db_path(&db_path, key, DatabaseRole::Repository).await
        }
        LocalIdentityTarget::ExplicitDb(db_path) => {
            read_config_entry_from_db_path(db_path, key, DatabaseRole::Repository).await
        }
        LocalIdentityTarget::None => Ok(None),
    }
}

async fn local_config_entry_for_target_case_insensitive(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<ConfigKvEntry>> {
    match local_target {
        LocalIdentityTarget::CurrentRepo => {
            let storage = match current_repo_storage_dir() {
                Ok(storage) => storage,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(error).context("failed to resolve current repository storage");
                }
            };
            let db_path = storage.join(crate::utils::util::DATABASE);
            read_config_entry_from_db_path_case_insensitive(&db_path, key, DatabaseRole::Repository)
                .await
        }
        LocalIdentityTarget::ExplicitDb(db_path) => {
            read_config_entry_from_db_path_case_insensitive(db_path, key, DatabaseRole::Repository)
                .await
        }
        LocalIdentityTarget::None => Ok(None),
    }
}

async fn local_config_entries_for_target_case_insensitive(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Vec<ConfigKvEntry>> {
    match local_target {
        LocalIdentityTarget::CurrentRepo => {
            let storage = match current_repo_storage_dir() {
                Ok(storage) => storage,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(error) => {
                    return Err(error).context("failed to resolve current repository storage");
                }
            };
            let db_path = storage.join(crate::utils::util::DATABASE);
            read_config_entries_from_db_path_case_insensitive(
                &db_path,
                key,
                DatabaseRole::Repository,
            )
            .await
        }
        LocalIdentityTarget::ExplicitDb(db_path) => {
            read_config_entries_from_db_path_case_insensitive(
                db_path,
                key,
                DatabaseRole::Repository,
            )
            .await
        }
        LocalIdentityTarget::None => Ok(Vec::new()),
    }
}

async fn local_config_entries_for_keys_for_target_case_insensitive(
    local_target: LocalIdentityTarget<'_>,
    keys: &[&str],
) -> Result<Vec<(String, ConfigKvEntry)>> {
    match local_target {
        LocalIdentityTarget::CurrentRepo => {
            let storage = match current_repo_storage_dir() {
                Ok(storage) => storage,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(error) => {
                    return Err(error).context("failed to resolve current repository storage");
                }
            };
            let db_path = storage.join(crate::utils::util::DATABASE);
            read_config_entries_for_keys_from_db_path_case_insensitive(
                &db_path,
                keys,
                DatabaseRole::Repository,
            )
            .await
        }
        LocalIdentityTarget::ExplicitDb(db_path) => {
            read_config_entries_for_keys_from_db_path_case_insensitive(
                db_path,
                keys,
                DatabaseRole::Repository,
            )
            .await
        }
        LocalIdentityTarget::None => Ok(Vec::new()),
    }
}

/// Look up a `vault.env.<name>` value from the global config DB.
///
/// Returns `Ok(None)` if the global DB does not exist (user has never
/// configured global settings). Otherwise behaves like
/// [`local_env_value_for_target`].
async fn global_env_value(name: &str, vault_key: &str) -> Result<Option<String>> {
    let Some(global_path) = global_config_path_for_read().await else {
        return Ok(None);
    };

    let Some(entry) =
        read_config_entry_from_db_path(&global_path, vault_key, DatabaseRole::GlobalConfig).await?
    else {
        return Ok(None);
    };

    if entry.encrypted {
        let plaintext = decrypt_value(&entry.value, "global")
            .await
            .context(format!(
                "failed to decrypt vault.env.{name} from global config"
            ))?;
        return Ok(Some(plaintext));
    }

    Ok(Some(entry.value))
}

/// Read a (non-vault) config value scoped to the given local target.
///
/// Used by [`read_cascaded_config_value`]; differs from
/// [`local_env_value_for_target`] in that it skips vault decryption and
/// trims whitespace-only values to `None`.
async fn local_config_value_for_target(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<String>> {
    match local_target {
        LocalIdentityTarget::CurrentRepo => {
            let storage = match current_repo_storage_dir() {
                Ok(storage) => storage,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(error).context("failed to resolve current repository storage");
                }
            };
            let db_path = storage.join(DATABASE);
            read_config_value_from_db_path(&db_path, key, DatabaseRole::Repository).await
        }
        LocalIdentityTarget::ExplicitDb(db_path) => {
            read_config_value_from_db_path(db_path, key, DatabaseRole::Repository).await
        }
        LocalIdentityTarget::None => Ok(None),
    }
}

/// Read a single key from the global config DB, returning `Ok(None)` if no
/// global DB exists or the key is missing.
async fn global_config_value(key: &str) -> Result<Option<String>> {
    let Some(db_path) = global_config_path_for_read().await else {
        return Ok(None);
    };
    global_config_value_at(&db_path, key).await
}

/// Read a raw global config entry without materializing or migrating the
/// global configuration database.
///
/// Request-time probes such as HTTP authentication must treat an absent
/// configuration store as a cheap miss. In particular, they must not create a
/// database merely because an unauthenticated request was made. The pure path
/// resolver preserves a legacy store as a readable source without triggering
/// its one-time migration.
pub(crate) async fn read_global_config_entry_without_creation(
    key: &str,
) -> Result<Option<ConfigKvEntry>> {
    let Some(db_path) = global_config_path_without_creation()? else {
        return Ok(None);
    };
    read_config_entry_from_db_path(&db_path, key, DatabaseRole::GlobalConfig).await
}

/// Path-parameterised body of [`global_config_value`] so the P0-12
/// future-schema carve-out is unit-testable without mutating process env.
async fn global_config_value_at(db_path: &Path, key: &str) -> Result<Option<String>> {
    match read_config_value_from_db_path(db_path, key, DatabaseRole::GlobalConfig).await {
        Ok(value) => Ok(value),
        Err(error) => {
            skip_global_scope_if_schema_future(db_path, error).await?;
            Ok(None)
        }
    }
}

/// Decide whether a failed global-config read may be skipped (plan-20260708
/// P0-12): a global config DB whose schema is newer than this binary must not
/// hard-fail commands that only consult it for config defaults — the
/// dispatch-level guard has already fail-closed the commands that genuinely
/// need global storage config, and every other command continues with the
/// global scope ignored after the deduplicated schema warning. Any other read
/// failure stays fail-closed with the original error.
pub(crate) async fn skip_global_scope_if_schema_future(
    db_path: &Path,
    error: anyhow::Error,
) -> Result<()> {
    match crate::utils::client_storage::inspect_global_config_schema_future_at_path(db_path).await {
        Some(future) => {
            crate::utils::client_storage::emit_global_config_schema_future_warning(
                &future,
                "ignoring global config values for this command",
            );
            Ok(())
        }
        None => Err(error),
    }
}

/// Best-effort local→global cascade read over FRESH short-lived connections,
/// for sync callers that drive it from a helper thread with its own runtime
/// ([`crate::utils::util::optional_cascaded_config_path`]'s worker). The
/// shared per-path connection cache is deliberately BYPASSED here: a cached
/// pool's return/notify tasks live on the runtime that created it, and the
/// sync wrapper blocks that runtime's only thread while this read runs — an
/// acquire through the cache can then only end by exhausting sqlx's 30 s
/// acquire timeout (observed as two ~28.7 s stalls per `libra add` under the
/// single-threaded test harness; the same stranding class
/// `internal::db`'s pool-size invariant documents). Fresh connections make
/// the read self-contained on the worker's runtime.
///
/// Semantics vs [`read_cascaded_config_value`]: same trim/empty-is-missing
/// value mapping and the same local→global order. Failure isolation
/// (Codex r12): only a scope that PROVABLY has no value (store absent, key
/// absent, or empty after trim) falls through — a local store that exists
/// but cannot be read (lock contention, corrupt/incompatible schema) or
/// holds an ENCRYPTED entry ends the whole lookup with `None`, never
/// letting global override a failing local scope. Schema posture: the open
/// neither inspects nor migrates — a store whose `config_kv` is still
/// queryable (including a future schema, whose additive migrations keep the
/// table readable) answers normally, and a store whose shape broke the
/// query answers `Unusable` → `None`, silently (the dispatch-level policy
/// owns the deduplicated future-schema user warning). This path serves
/// optional plaintext keys such as `core.excludesFile` and is best-effort
/// by contract.
pub async fn read_cascaded_config_value_fresh_conn(key: &str) -> Option<String> {
    if let Some(entry) = current_cli_config_override_last(key)
        && let Some(value) = trim_non_empty_config_value(entry.value)
    {
        return Some(value);
    }
    let storage_dir = match current_repo_storage_dir() {
        Ok(storage) => Some(storage),
        // Not inside a repository: local scope is genuinely absent.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        // Repository resolution itself failed: same fail-quiet rule as a
        // failing local store — do not let global answer for it.
        Err(_) => return None,
    };
    let local_db = storage_dir.map(|storage| storage.join(DATABASE));
    let global_db = global_config_path_for_read().await;
    read_cascaded_fresh_conn_at(local_db.as_deref(), global_db.as_deref(), key).await
}

/// Case-insensitive `config_kv` lookup used by the read-only cascade when the
/// exact key has no row. Returns `(value, encrypted)` for the newest row.
async fn config_kv_ci_lookup<C>(
    conn: &C,
    key: &str,
) -> Result<Option<(String, bool)>, sea_orm::DbErr>
where
    C: sea_orm::ConnectionTrait,
{
    let row = conn
        .query_one_raw(sea_orm::Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT value, encrypted FROM config_kv WHERE LOWER(key) = LOWER(?) ORDER BY id DESC LIMIT 1",
            [key.into()],
        ))
        .await?;
    Ok(row.and_then(|row| {
        let value = row.try_get::<String>("", "value").ok()?;
        let encrypted = row.try_get::<i64>("", "encrypted").unwrap_or(0) != 0;
        Some((value, encrypted))
    }))
}

/// Path-parameterised body of [`read_cascaded_config_value_fresh_conn`] so
/// the failure-isolation matrix is unit-testable without cwd games.
async fn read_cascaded_fresh_conn_at(
    local_db: Option<&Path>,
    global_db: Option<&Path>,
    key: &str,
) -> Option<String> {
    if let Some(entry) = current_cli_config_override_last(key)
        && let Some(value) = trim_non_empty_config_value(entry.value)
    {
        return Some(value);
    }
    /// Per-scope outcome — the three-way split is the point (Codex r12):
    /// only a scope that PROVABLY holds no value falls through to the next
    /// one. A failing local store must not let a configured global value
    /// take over (the cached-pool cascade would have errored the whole
    /// lookup there), and an encrypted local entry terminates the cascade
    /// the same way the old reader's ciphertext value did (the value was
    /// unusable, but global was never consulted).
    enum ScopeRead {
        Value(String),
        Absent,
        Unusable,
    }

    async fn fresh_conn_read(db_path: &Path, key: &str, role: DatabaseRole) -> ScopeRead {
        if let Some(entries) = match read_git_config_env_entries_for_db_path(db_path, role).await {
            Ok(entries) => entries,
            Err(_) => return ScopeRead::Unusable,
        } {
            let Some(entry) = entries
                .into_iter()
                .rev()
                .find(|entry| git_config_key_matches(&entry.key, key))
            else {
                return ScopeRead::Absent;
            };
            if entry.encrypted {
                return ScopeRead::Unusable;
            }
            let trimmed = entry.value.trim();
            return if trimmed.is_empty() {
                ScopeRead::Absent
            } else {
                ScopeRead::Value(trimmed.to_string())
            };
        }
        match detect_config_backend_for_db_path(db_path, role) {
            crate::storage::StorageBackendKind::Redb => {
                let store = match open_redb_config_store_for_db_path(db_path, role).await {
                    Ok(Some(store)) => store,
                    Ok(None) => return ScopeRead::Absent,
                    Err(_) => return ScopeRead::Unusable,
                };
                match ConfigKv::get_with_store(store.as_ref(), key).await {
                    Ok(Some(entry)) if entry.encrypted => ScopeRead::Unusable,
                    Ok(Some(entry)) => {
                        let trimmed = entry.value.trim();
                        if trimmed.is_empty() {
                            ScopeRead::Absent
                        } else {
                            ScopeRead::Value(trimmed.to_string())
                        }
                    }
                    Ok(None) => match ConfigKv::list_all_with_store(store.as_ref()).await {
                        Ok(entries) => match entries
                            .into_iter()
                            .rev()
                            .find(|entry| entry.key.eq_ignore_ascii_case(key))
                        {
                            Some(entry) if entry.encrypted => ScopeRead::Unusable,
                            Some(entry) => {
                                let trimmed = entry.value.trim();
                                if trimmed.is_empty() {
                                    ScopeRead::Absent
                                } else {
                                    ScopeRead::Value(trimmed.to_string())
                                }
                            }
                            None => ScopeRead::Absent,
                        },
                        Err(_) => ScopeRead::Unusable,
                    },
                    Err(_) => ScopeRead::Unusable,
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                // `try_exists`, not `exists` (Codex r13): `exists()` answers false
                // for metadata/access ERRORS too, which would misclassify an
                // unreadable store as Absent and let global answer for it. Only a
                // proven NotFound is Absent; any other metadata failure is
                // Unusable.
                match db_path.try_exists() {
                    Ok(true) => {}
                    Ok(false) => return ScopeRead::Absent,
                    Err(_) => return ScopeRead::Unusable,
                }
                // No schema inspection/migration on open: this best-effort READ
                // path must never mutate the store it reads (a 200 ms busy timeout
                // against a concurrent writer could half-apply migrations). An
                // incompatible schema surfaces as a query error → Unusable.
                let conn = match schema::open_readonly_connection_for_role(
                    db_path,
                    std::time::Duration::from_millis(200),
                    role,
                )
                .await
                {
                    Ok(conn) => conn,
                    Err(_) => return ScopeRead::Unusable,
                };
                match ConfigKv::get_with_conn(&conn, key).await {
                    Ok(Some(entry)) if entry.encrypted => ScopeRead::Unusable,
                    Ok(Some(entry)) => {
                        let trimmed = entry.value.trim();
                        if trimmed.is_empty() {
                            ScopeRead::Absent
                        } else {
                            ScopeRead::Value(trimmed.to_string())
                        }
                    }
                    // Git config keys are case-insensitive; honour any spelling of the
                    // same key (e.g. `core.attributesfile` for `core.attributesFile`).
                    Ok(None) => match config_kv_ci_lookup(&conn, key).await {
                        Ok(Some((_value, true))) => ScopeRead::Unusable,
                        Ok(Some((value, false))) => {
                            let trimmed = value.trim();
                            if trimmed.is_empty() {
                                ScopeRead::Absent
                            } else {
                                ScopeRead::Value(trimmed.to_string())
                            }
                        }
                        Ok(None) => ScopeRead::Absent,
                        Err(_) => ScopeRead::Unusable,
                    },
                    Err(_) => ScopeRead::Unusable,
                }
            }
        }
    }

    if let Some(local) = local_db {
        match fresh_conn_read(local, key, DatabaseRole::Repository).await {
            ScopeRead::Value(value) => return Some(value),
            ScopeRead::Absent => {}
            ScopeRead::Unusable => return None,
        }
    }
    match fresh_conn_read(global_db?, key, DatabaseRole::GlobalConfig).await {
        ScopeRead::Value(value) => Some(value),
        ScopeRead::Absent | ScopeRead::Unusable => None,
    }
}

/// Local repository reads retain their existing cache/upgrade behavior.
/// Global and system reads have no creation or migration authority.
async fn open_scoped_config_reader(
    db_path: &Path,
    role: DatabaseRole,
) -> Result<DatabaseConnection> {
    match detect_config_backend_for_db_path(db_path, role) {
        crate::storage::StorageBackendKind::Redb => Err(anyhow!(
            "config database '{}' uses redb storage; SQLite reader is unavailable",
            db_path.display()
        )),
        crate::storage::StorageBackendKind::Sqlite => match role {
            DatabaseRole::Repository => {
                if use_standalone_repo_reader() {
                    schema::open_readonly_connection_for_role(
                        db_path,
                        std::time::Duration::from_secs(30),
                        role,
                    )
                    .await
                    .map_err(Into::into)
                } else {
                    get_db_conn_instance_for_path(db_path)
                        .await
                        .map_err(Into::into)
                }
            }
            DatabaseRole::GlobalConfig | DatabaseRole::SystemConfig => {
                let conn = schema::open_readonly_connection_for_role(
                    db_path,
                    std::time::Duration::from_secs(30),
                    role,
                )
                .await?;
                schema::check_configuration_schema(&conn, role).await?;
                Ok(conn)
            }
            DatabaseRole::Derived | DatabaseRole::Capture => Err(anyhow!(
                "{role} databases cannot supply configuration defaults; select the owning configuration scope"
            )),
        },
    }
}

async fn scoped_config_has_kv(conn: &DatabaseConnection, role: DatabaseRole) -> Result<bool> {
    if role == DatabaseRole::Repository {
        // Do not hide a broken repository table behind configuration fallback.
        return Ok(true);
    }
    schema::configuration_has_kv(conn, role)
        .await
        .map_err(Into::into)
}

/// Read a config value from `db_path`, trimming whitespace and treating empty
/// strings as missing. Used for non-vault keys where surrounding whitespace
/// is almost certainly a typo.
async fn read_config_value_from_db_path(
    db_path: &Path,
    key: &str,
    role: DatabaseRole,
) -> Result<Option<String>> {
    let entry = read_config_entry_from_db_path(db_path, key, role).await?;
    Ok(entry.and_then(|entry| {
        let trimmed = entry.value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }))
}

/// Open the SQLite DB at `db_path` and read a single `config_kv` entry.
///
/// Returns `Ok(None)` when the file does not exist (so callers can probe
/// optional config locations cheaply). Errors are wrapped with the path so
/// the user can diagnose `permission denied`/`schema mismatch` problems.
fn detect_config_backend_for_db_path(
    db_path: &Path,
    role: DatabaseRole,
) -> crate::storage::StorageBackendKind {
    use crate::storage::{
        StorageBackendKind,
        config_store::{
            CONFIG_REDB_FILE_NAME, ConfigScopeAuthority, inspect_config_scope_authority,
        },
    };
    if db_path
        .file_name()
        .is_some_and(|name| name == CONFIG_REDB_FILE_NAME)
        || db_path.extension().is_some_and(|ext| ext == "redb")
    {
        return StorageBackendKind::Redb;
    }
    let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return StorageBackendKind::Sqlite;
    };
    match role {
        DatabaseRole::Repository => {
            if crate::storage::runtime::has_redb_storage_markers(parent)
                && matches!(
                    crate::storage::runtime::detect_repo_backend(parent),
                    Ok(StorageBackendKind::Redb)
                )
            {
                StorageBackendKind::Redb
            } else {
                StorageBackendKind::Sqlite
            }
        }
        DatabaseRole::GlobalConfig | DatabaseRole::SystemConfig => {
            let is_standard_name = db_path.file_name().is_some_and(|name| {
                name == crate::storage::CONFIG_SQLITE_FILE_NAME || name == CONFIG_REDB_FILE_NAME
            });
            if !is_standard_name {
                return StorageBackendKind::Sqlite;
            }
            match inspect_config_scope_authority(parent, role) {
                Ok(ConfigScopeAuthority::Manifest { manifest, .. }) => manifest.backend,
                Ok(ConfigScopeAuthority::UnmanifestedRedb { .. }) => StorageBackendKind::Redb,
                _ => StorageBackendKind::Sqlite,
            }
        }
        _ => StorageBackendKind::Sqlite,
    }
}

async fn open_redb_config_store_for_db_path(
    db_path: &Path,
    role: DatabaseRole,
) -> Result<Option<std::sync::Arc<dyn crate::storage::ConfigStore>>> {
    let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(None);
    };
    let result = match role {
        DatabaseRole::Repository => {
            crate::storage::runtime::open_repo_config_store_read_only(parent).await
        }
        DatabaseRole::GlobalConfig | DatabaseRole::SystemConfig => {
            crate::storage::config_store::open_config_scope_for_read(
                parent,
                role,
                crate::storage::StorageBackendKind::Redb,
            )
            .await
        }
        DatabaseRole::Derived | DatabaseRole::Capture => {
            return Err(anyhow!(
                "{role} databases cannot supply configuration defaults; select the owning configuration scope"
            ));
        }
    };
    match result {
        Ok(store) => Ok(Some(store)),
        Err(crate::storage::error::StorageBackendError::NotFound { .. }) => Ok(None),
        Err(err) => Err(err)
            .with_context(|| format!("failed to open redb config store at '{}'", parent.display())),
    }
}

async fn read_config_entry_from_db_path(
    db_path: &Path,
    key: &str,
    role: DatabaseRole,
) -> Result<Option<ConfigKvEntry>> {
    if let Some(entries) = read_git_config_env_entries_for_db_path(db_path, role).await? {
        return Ok(entries
            .into_iter()
            .rev()
            .find(|entry| git_config_key_matches(&entry.key, key)));
    }
    match detect_config_backend_for_db_path(db_path, role) {
        crate::storage::StorageBackendKind::Redb => {
            let Some(store) = open_redb_config_store_for_db_path(db_path, role).await? else {
                return Ok(None);
            };
            ConfigKv::get_with_store(store.as_ref(), key)
                .await
                .with_context(|| {
                    format!(
                        "failed to query '{key}' from redb config store '{}'",
                        db_path.display()
                    )
                })
        }
        crate::storage::StorageBackendKind::Sqlite => {
            if !db_path.try_exists().with_context(|| {
                format!("failed to inspect config database '{}'", db_path.display())
            })? {
                return Ok(None);
            }

            let conn = open_scoped_config_reader(db_path, role)
                .await
                .with_context(|| {
                    format!("failed to open config database '{}'", db_path.display())
                })?;
            if !scoped_config_has_kv(&conn, role).await? {
                return Ok(None);
            }
            ConfigKv::get_with_conn(&conn, key).await.with_context(|| {
                format!(
                    "failed to query '{key}' from config database '{}'",
                    db_path.display()
                )
            })
        }
    }
}

pub async fn read_local_config_value_from_db_path(
    db_path: &Path,
    key: &str,
) -> Result<Option<String>> {
    let entry =
        read_config_entry_from_db_path_case_insensitive(db_path, key, DatabaseRole::Repository)
            .await?;
    Ok(entry.map(|e| e.value))
}

pub(crate) async fn read_config_entry_from_db_path_case_insensitive(
    db_path: &Path,
    key: &str,
    role: DatabaseRole,
) -> Result<Option<ConfigKvEntry>> {
    record_persistent_config_open();
    if let Some(entries) = read_git_config_env_entries_for_db_path(db_path, role).await? {
        return Ok(entries
            .into_iter()
            .rev()
            .find(|entry| git_config_key_matches(&entry.key, key)));
    }
    match detect_config_backend_for_db_path(db_path, role) {
        crate::storage::StorageBackendKind::Redb => {
            let Some(store) = open_redb_config_store_for_db_path(db_path, role).await? else {
                return Ok(None);
            };
            let entries = ConfigKv::list_all_with_store(store.as_ref())
                .await
                .with_context(|| {
                    format!(
                        "failed to query '{key}' from redb config store '{}'",
                        db_path.display()
                    )
                })?;
            if let Some(entry) = entries
                .into_iter()
                .rev()
                .find(|entry| git_config_key_matches(&entry.key, key))
            {
                return Ok(Some(entry));
            }
            let Some((section, subsection, variable)) = split_git_config_key(key) else {
                return Ok(None);
            };
            let legacy_entries = store.list_legacy_entries().await.with_context(|| {
                format!(
                    "failed to query legacy config for '{key}' from redb config store '{}'",
                    db_path.display()
                )
            })?;
            Ok(legacy_entries
                .into_iter()
                .rev()
                .find(|entry| {
                    entry.configuration.eq_ignore_ascii_case(section)
                        && entry.name.as_deref() == subsection
                        && entry.key.eq_ignore_ascii_case(variable)
                })
                .map(|entry| ConfigKvEntry {
                    key: key.to_string(),
                    value: entry.value,
                    encrypted: false,
                }))
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let exists = db_path.try_exists().with_context(|| {
                format!("failed to inspect config database '{}'", db_path.display())
            })?;
            if !exists {
                return Ok(None);
            }

            let Some((section, subsection, variable)) = split_git_config_key(key) else {
                return Ok(None);
            };
            let conn = open_scoped_config_reader(db_path, role)
                .await
                .with_context(|| {
                    format!("failed to open config database '{}'", db_path.display())
                })?;

            let entries = if scoped_config_has_kv(&conn, role).await? {
                config_kv::Entity::find()
                    .order_by_desc(config_kv::Column::Id)
                    .all(&conn)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to query '{key}' from config database '{}'",
                            db_path.display()
                        )
                    })?
            } else {
                Vec::new()
            };
            if let Some(entry) = entries
                .iter()
                .find(|entry| git_config_key_matches(&entry.key, key))
            {
                return Ok(Some(ConfigKvEntry::from_model(entry)));
            }

            // A database missing the legacy `config` table entirely has no legacy rows
            // by construction. Probing first keeps a store whose bootstrap omitted the
            // table from failing every lookup with `no such table: config` (which made
            // `libra init` unusable from `$HOME`, where the config cascade reads the
            // home DB as the local scope).
            let has_legacy_table =
                crate::internal::db::sqlite_schema_contains(&conn, "table", "config")
                    .await
                    .with_context(|| {
                        format!(
                            "failed to inspect legacy config schema in database '{}'",
                            db_path.display()
                        )
                    })?;
            if !has_legacy_table {
                return Ok(None);
            }
            let legacy_entries = config::Entity::find()
                .order_by_desc(config::Column::Id)
                .all(&conn)
                .await
                .with_context(|| {
                    format!(
                        "failed to query legacy config for '{key}' from database '{}'",
                        db_path.display()
                    )
                })?;
            Ok(legacy_entries
                .iter()
                .find(|entry| {
                    entry.configuration.eq_ignore_ascii_case(section)
                        && entry.name.as_deref() == subsection
                        && entry.key.eq_ignore_ascii_case(variable)
                })
                .map(|entry| ConfigKvEntry {
                    key: key.to_string(),
                    value: entry.value.clone(),
                    encrypted: false,
                }))
        }
    }
}

async fn read_config_entries_from_db_path_case_insensitive(
    db_path: &Path,
    key: &str,
    role: DatabaseRole,
) -> Result<Vec<ConfigKvEntry>> {
    if let Some(entries) = read_git_config_env_entries_for_db_path(db_path, role).await? {
        return Ok(entries
            .into_iter()
            .filter(|entry| git_config_key_matches(&entry.key, key))
            .collect());
    }
    match detect_config_backend_for_db_path(db_path, role) {
        crate::storage::StorageBackendKind::Redb => {
            let Some(store) = open_redb_config_store_for_db_path(db_path, role)
                .await
                .with_context(|| {
                    format!(
                        "failed to open redb config store '{}' for '{key}'",
                        db_path.display()
                    )
                })?
            else {
                return Ok(Vec::new());
            };
            let entries = ConfigKv::list_all_with_store(store.as_ref())
                .await
                .with_context(|| {
                    format!(
                        "failed to query '{key}' from redb config store '{}'",
                        db_path.display()
                    )
                })?;
            let matched: Vec<ConfigKvEntry> = entries
                .into_iter()
                .filter(|entry| git_config_key_matches(&entry.key, key))
                .collect();
            if !matched.is_empty() {
                return Ok(matched);
            }
            let Some((section, subsection, variable)) = split_git_config_key(key) else {
                return Ok(Vec::new());
            };
            let legacy_entries = store.list_legacy_entries().await.with_context(|| {
                format!(
                    "failed to query legacy config for '{key}' from redb config store '{}'",
                    db_path.display()
                )
            })?;
            Ok(legacy_entries
                .into_iter()
                .filter(|entry| {
                    entry.configuration.eq_ignore_ascii_case(section)
                        && entry.name.as_deref() == subsection
                        && entry.key.eq_ignore_ascii_case(variable)
                })
                .map(|entry| ConfigKvEntry {
                    key: key.to_string(),
                    value: entry.value,
                    encrypted: false,
                })
                .collect())
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let exists = db_path.try_exists().with_context(|| {
                format!(
                    "failed to inspect config database '{}' for '{key}'",
                    db_path.display()
                )
            })?;
            if !exists {
                return Ok(Vec::new());
            }

            let Some((section, subsection, variable)) = split_git_config_key(key) else {
                return Ok(Vec::new());
            };
            let conn = open_scoped_config_reader(db_path, role)
                .await
                .with_context(|| {
                    format!(
                        "failed to open config database '{}' for '{key}'",
                        db_path.display()
                    )
                })?;

            let entries = if scoped_config_has_kv(&conn, role).await? {
                config_kv::Entity::find()
                    .order_by_asc(config_kv::Column::Id)
                    .all(&conn)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to query '{key}' from config database '{}'",
                            db_path.display()
                        )
                    })?
            } else {
                Vec::new()
            };
            let matched: Vec<ConfigKvEntry> = entries
                .iter()
                .filter(|entry| git_config_key_matches(&entry.key, key))
                .map(ConfigKvEntry::from_model)
                .collect();
            if !matched.is_empty() {
                return Ok(matched);
            }

            let has_legacy_table =
                crate::internal::db::sqlite_schema_contains(&conn, "table", "config")
                    .await
                    .with_context(|| {
                        format!(
                            "failed to inspect legacy config schema in database '{}' for '{key}'",
                            db_path.display()
                        )
                    })?;
            if !has_legacy_table {
                return Ok(Vec::new());
            }
            let legacy_entries = config::Entity::find()
                .order_by_asc(config::Column::Id)
                .all(&conn)
                .await
                .with_context(|| {
                    format!(
                        "failed to query legacy config for '{key}' from database '{}'",
                        db_path.display()
                    )
                })?;
            Ok(legacy_entries
                .iter()
                .filter(|entry| {
                    entry.configuration.eq_ignore_ascii_case(section)
                        && entry.name.as_deref() == subsection
                        && entry.key.eq_ignore_ascii_case(variable)
                })
                .map(|entry| ConfigKvEntry {
                    key: key.to_string(),
                    value: entry.value.clone(),
                    encrypted: false,
                })
                .collect())
        }
    }
}

async fn read_config_entries_for_keys_from_db_path_case_insensitive(
    db_path: &Path,
    keys: &[&str],
    role: DatabaseRole,
) -> Result<Vec<(String, ConfigKvEntry)>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(entries) = read_git_config_env_entries_for_db_path(db_path, role).await? {
        let mut matched = Vec::new();
        for entry in entries {
            if let Some(&requested) = keys
                .iter()
                .find(|&&key| git_config_key_matches(&entry.key, key))
            {
                matched.push((requested.to_string(), entry));
            }
        }
        return Ok(matched);
    }
    let keys_label = keys.join(", ");
    let parsed_keys: Vec<(&str, &str, Option<&str>, &str)> = keys
        .iter()
        .filter_map(|&k| split_git_config_key(k).map(|(s, sub, v)| (k, s, sub, v)))
        .collect();

    match detect_config_backend_for_db_path(db_path, role) {
        crate::storage::StorageBackendKind::Redb => {
            let Some(store) = open_redb_config_store_for_db_path(db_path, role)
                .await
                .with_context(|| {
                    format!(
                        "failed to open redb config store '{}' for '{keys_label}'",
                        db_path.display()
                    )
                })?
            else {
                return Ok(Vec::new());
            };
            let entries = ConfigKv::list_all_with_store(store.as_ref())
                .await
                .with_context(|| {
                    format!(
                        "failed to query '{keys_label}' from redb config store '{}'",
                        db_path.display()
                    )
                })?;
            let mut matched = Vec::new();
            let mut seen_keys = std::collections::HashSet::new();
            for entry in entries {
                if let Some(&requested) = keys
                    .iter()
                    .find(|&&k| git_config_key_matches(&entry.key, k))
                {
                    seen_keys.insert(requested);
                    matched.push((requested.to_string(), entry));
                }
            }
            let unmatched: Vec<_> = parsed_keys
                .iter()
                .copied()
                .filter(|(k, _, _, _)| !seen_keys.contains(k))
                .collect();
            if !unmatched.is_empty() {
                let legacy_entries = store.list_legacy_entries().await.with_context(|| {
                    format!(
                        "failed to query legacy config for '{keys_label}' from redb config store '{}'",
                        db_path.display()
                    )
                })?;
                for entry in legacy_entries {
                    if let Some((requested, _, _, _)) =
                        unmatched.iter().find(|(_, section, subsection, variable)| {
                            entry.configuration.eq_ignore_ascii_case(section)
                                && entry.name.as_deref() == *subsection
                                && entry.key.eq_ignore_ascii_case(variable)
                        })
                    {
                        matched.push((
                            (*requested).to_string(),
                            ConfigKvEntry {
                                key: (*requested).to_string(),
                                value: entry.value,
                                encrypted: false,
                            },
                        ));
                    }
                }
            }
            Ok(matched)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let exists = db_path.try_exists().with_context(|| {
                format!(
                    "failed to inspect config database '{}' for '{keys_label}'",
                    db_path.display()
                )
            })?;
            if !exists {
                return Ok(Vec::new());
            }

            let conn = open_scoped_config_reader(db_path, role)
                .await
                .with_context(|| {
                    format!(
                        "failed to open config database '{}' for '{keys_label}'",
                        db_path.display()
                    )
                })?;

            let entries = if scoped_config_has_kv(&conn, role).await? {
                config_kv::Entity::find()
                    .order_by_asc(config_kv::Column::Id)
                    .all(&conn)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to query '{keys_label}' from config database '{}'",
                            db_path.display()
                        )
                    })?
            } else {
                Vec::new()
            };
            let mut matched = Vec::new();
            let mut seen_keys = std::collections::HashSet::new();
            for entry in &entries {
                if let Some(&requested) = keys
                    .iter()
                    .find(|&&k| git_config_key_matches(&entry.key, k))
                {
                    seen_keys.insert(requested);
                    matched.push((requested.to_string(), ConfigKvEntry::from_model(entry)));
                }
            }
            let unmatched: Vec<_> = parsed_keys
                .iter()
                .copied()
                .filter(|(k, _, _, _)| !seen_keys.contains(k))
                .collect();
            if !unmatched.is_empty() {
                let has_legacy_table =
                    crate::internal::db::sqlite_schema_contains(&conn, "table", "config")
                        .await
                        .with_context(|| {
                            format!(
                                "failed to inspect legacy config schema in database '{}' for '{keys_label}'",
                                db_path.display()
                            )
                        })?;
                if has_legacy_table {
                    let legacy_entries = config::Entity::find()
                        .order_by_asc(config::Column::Id)
                        .all(&conn)
                        .await
                        .with_context(|| {
                            format!(
                                "failed to query legacy config for '{keys_label}' from database '{}'",
                                db_path.display()
                            )
                        })?;
                    for entry in &legacy_entries {
                        if let Some((requested, _, _, _)) =
                            unmatched.iter().find(|(_, section, subsection, variable)| {
                                entry.configuration.eq_ignore_ascii_case(section)
                                    && entry.name.as_deref() == *subsection
                                    && entry.key.eq_ignore_ascii_case(variable)
                            })
                        {
                            matched.push((
                                (*requested).to_string(),
                                ConfigKvEntry {
                                    key: (*requested).to_string(),
                                    value: entry.value.clone(),
                                    encrypted: false,
                                },
                            ));
                        }
                    }
                }
            }
            Ok(matched)
        }
    }
}

/// Split a Git-style dotted config key into section, optional subsection, and
/// variable. The final dot separates the variable so branch names containing
/// dots remain intact.
fn split_git_config_key(key: &str) -> Option<(&str, Option<&str>, &str)> {
    let (section, remainder) = key.split_once('.')?;
    if let Some((subsection, variable)) = remainder.rsplit_once('.') {
        Some((section, Some(subsection), variable))
    } else {
        Some((section, None, remainder))
    }
}

fn git_config_key_matches(stored: &str, requested: &str) -> bool {
    let Some((requested_section, requested_subsection, requested_variable)) =
        split_git_config_key(requested)
    else {
        return false;
    };
    let Some((stored_section, stored_subsection, stored_variable)) = split_git_config_key(stored)
    else {
        return false;
    };

    stored_section.eq_ignore_ascii_case(requested_section)
        && stored_subsection == requested_subsection
        && stored_variable.eq_ignore_ascii_case(requested_variable)
}

// ─────────────────────────────────────────────────────────────────────────────
// Invocation-scoped CLI `-c <key>=<value>` override parsing & snapshot
// ─────────────────────────────────────────────────────────────────────────────

/// Failure returned when parsing a CLI `-c <key>=<value>` override token.
///
/// Error formatting never includes the override value so protected-key
/// diagnostics stay leak-free even on malformed keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigOverrideParseError {
    /// Raw operand contained no `=` delimiter (`-c key` without `=value`).
    MissingEquals,
    /// Key contained no `.` separating section and variable.
    MissingDot,
    /// Section segment before the first `.` was empty.
    EmptySection,
    /// Section segment did not start with an ASCII letter (`A-Z` / `a-z`).
    InvalidSectionStart,
    /// Section segment contained a character outside ASCII alphanumeric and `-`.
    InvalidSectionChar,
    /// Variable segment after the last `.` was empty.
    EmptyVariable,
    /// Variable segment did not start with an ASCII letter (`A-Z` / `a-z`).
    InvalidVariableStart,
    /// Variable segment contained a character outside ASCII alphanumeric and `-`.
    InvalidVariableChar,
    /// Optional subsection between the first and last `.` was empty (e.g. `core..var`).
    EmptySubsection,
    /// Optional subsection contained a control character.
    InvalidSubsectionControlChar,
    /// Key belongs to a protected/reserved namespace and cannot be overridden via `-c`.
    ///
    /// Display formatting never echoes the override value.
    ProtectedKey { key: String },
}

impl std::fmt::Display for ConfigOverrideParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingEquals => write!(
                f,
                "invalid configuration override: expected '<key>=<value>' (missing '=')"
            ),
            Self::MissingDot => write!(
                f,
                "invalid configuration key: expected '<section>[.<subsection>].<variable>'"
            ),
            Self::EmptySection => write!(
                f,
                "invalid configuration key: section name must not be empty"
            ),
            Self::InvalidSectionStart => write!(
                f,
                "invalid configuration key: section name must start with an ASCII letter"
            ),
            Self::InvalidSectionChar => write!(
                f,
                "invalid configuration key: section name may contain only ASCII letters, digits, and '-'"
            ),
            Self::EmptyVariable => write!(
                f,
                "invalid configuration key: variable name must not be empty"
            ),
            Self::InvalidVariableStart => write!(
                f,
                "invalid configuration key: variable name must start with an ASCII letter"
            ),
            Self::InvalidVariableChar => write!(
                f,
                "invalid configuration key: variable name may contain only ASCII letters, digits, and '-'"
            ),
            Self::EmptySubsection => write!(
                f,
                "invalid configuration key: subsection name must not be empty"
            ),
            Self::InvalidSubsectionControlChar => write!(
                f,
                "invalid configuration key: subsection name must not contain control characters"
            ),
            Self::ProtectedKey { key } => {
                let reason = protected_cli_override_reason(key)
                    .unwrap_or("protected key cannot be overridden via '-c'");
                write!(f, "configuration key '{key}' is protected: {reason}")
            }
        }
    }
}

impl std::error::Error for ConfigOverrideParseError {}

/// Authoritative classification of protected/reserved CLI `-c` configuration
/// keys that must be rejected before any repository/config side effect.
///
/// Reuses [`is_vault_internal_key`] and [`is_sensitive_key`] directly without
/// duplicating secret keyword lists (CO-14, CO-27, CO-28).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectedCliOverrideClass {
    /// `core.objectformat` (fixed at `libra init`).
    RepositoryObjectFormat,
    /// `upgrade.*` (managed via `libra config --global` / `libra upgrade`).
    UpgradeNamespace,
    /// `include.*` and `includeIf.*` (DEFER-CFG-03; unsupported via `-c`).
    ConfigInclude,
    /// `auth.token.*` (owned exclusively by `libra auth`).
    AuthOwner,
    /// `vault.env.*`, `*.privkey`, `vault.unsealkey`, `vault.roottoken*`,
    /// `vault.gpg.seckey_enc`, and any other [`is_vault_internal_key`] match.
    VaultInternal,
    /// `core.askpass` and any general [`is_sensitive_key`] match (retaining
    /// the existing `pubkey`/`publickey` exemption).
    SensitiveKey,
}

impl ProtectedCliOverrideClass {
    /// Fixed, value-free diagnostic reason for this protected-key class.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::RepositoryObjectFormat => {
                "repository object format is fixed at init and cannot be overridden via '-c'; recreate the repository with `libra init --object-format <sha1|sha256>`"
            }
            Self::UpgradeNamespace => {
                "reserved 'upgrade.*' settings are managed via `libra config --global` and `libra upgrade` and cannot be overridden via '-c'"
            }
            Self::ConfigInclude => {
                "conditional/file config includes (`include.*`/`includeIf.*`) are not supported via '-c'"
            }
            Self::AuthOwner => {
                "host authentication token keys (`auth.token.*`) are owned by `libra auth` and cannot be overridden via '-c'"
            }
            Self::VaultInternal => {
                "vault credential key cannot be overridden via '-c'; manage it via `libra config` or `libra auth`"
            }
            Self::SensitiveKey => {
                "sensitive key cannot be overridden via '-c'; store secrets via `libra config set` instead of command-line arguments"
            }
        }
    }
}

/// Classify whether a raw CLI `-c` config key is protected/reserved and cannot
/// be overridden via `-c`.
///
/// Called on the raw key (after splitting at the first `=`) BEFORE general key
/// syntax validation so legacy internal names containing `_` (such as
/// `vault.roottoken_enc` and `vault.gpg.seckey_enc`) fail closed as
/// [`ConfigOverrideParseError::ProtectedKey`] without echoing the value.
///
/// Reuses [`is_vault_internal_key`] and [`is_sensitive_key`] directly without
/// duplicating secret keyword lists.
pub fn classify_protected_cli_override_key(key: &str) -> Option<ProtectedCliOverrideClass> {
    let (section, _, _) = split_git_config_key(key)?;
    if section.is_empty() {
        return None;
    }
    let lower = key.to_ascii_lowercase();
    if lower == "core.objectformat" {
        return Some(ProtectedCliOverrideClass::RepositoryObjectFormat);
    }
    if lower.starts_with("upgrade.") {
        return Some(ProtectedCliOverrideClass::UpgradeNamespace);
    }
    if lower.starts_with("auth.token.") {
        return Some(ProtectedCliOverrideClass::AuthOwner);
    }
    if lower.starts_with("vault.env.")
        || lower.starts_with("vault.roottoken")
        || is_vault_internal_key(key)
    {
        return Some(ProtectedCliOverrideClass::VaultInternal);
    }
    if lower == "core.askpass" || is_sensitive_key(key) {
        return Some(ProtectedCliOverrideClass::SensitiveKey);
    }
    None
}

/// Classify whether a raw CLI `-c` config key is protected/reserved and return
/// a fixed diagnostic reason that never includes any value.
pub fn protected_cli_override_reason(key: &str) -> Option<&'static str> {
    classify_protected_cli_override_key(key).map(ProtectedCliOverrideClass::reason)
}

/// Returns `true` if `key` cannot be overridden via root `-c <key>=<value>`.
pub fn is_protected_cli_override_key(key: &str) -> bool {
    protected_cli_override_reason(key).is_some()
}

/// Split a raw `-c <key>=<value>` operand on the first `=` without validating
/// the key or copying the value.
pub fn split_cli_config_override(raw: &str) -> Result<(&str, &str), ConfigOverrideParseError> {
    raw.split_once('=')
        .ok_or(ConfigOverrideParseError::MissingEquals)
}

/// Split a raw `-c <key>[=<value>]` operand on the first `=`, returning
/// `(key, Some(value))` when `=` is present and `(key, None)` for a valueless
/// override (`-c <key>` without `=`).
pub fn split_cli_config_override_optional(raw: &str) -> (&str, Option<&str>) {
    match raw.split_once('=') {
        Some((key, value)) => (key, Some(value)),
        None => (raw, None),
    }
}

fn is_valid_config_key_first_char(ch: char) -> bool {
    ch.is_ascii_alphabetic()
}

fn is_valid_config_key_rest_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '-'
}

fn validate_config_key_identifier(
    part: &str,
    empty_err: ConfigOverrideParseError,
    start_err: ConfigOverrideParseError,
    rest_err: ConfigOverrideParseError,
) -> Result<(), ConfigOverrideParseError> {
    let mut chars = part.chars();
    let Some(first) = chars.next() else {
        return Err(empty_err);
    };
    if !is_valid_config_key_first_char(first) {
        return Err(start_err);
    }
    if !chars.all(is_valid_config_key_rest_char) {
        return Err(rest_err);
    }
    Ok(())
}

/// Canonical identity of a validated `<section>[.<subsection>].<variable>`
/// configuration key.
///
/// `section` and `variable` are ASCII case-insensitive (stored lowercased),
/// while `subsection` is preserved verbatim and compared case-sensitively.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConfigKeyIdentity {
    section: String,
    subsection: Option<String>,
    variable: String,
}

impl ConfigKeyIdentity {
    /// Parse and validate a dotted configuration key.
    pub fn parse(key: &str) -> Result<Self, ConfigOverrideParseError> {
        let Some((section, remainder)) = key.split_once('.') else {
            return Err(ConfigOverrideParseError::MissingDot);
        };
        validate_config_key_identifier(
            section,
            ConfigOverrideParseError::EmptySection,
            ConfigOverrideParseError::InvalidSectionStart,
            ConfigOverrideParseError::InvalidSectionChar,
        )?;
        let (subsection, variable) = match remainder.rsplit_once('.') {
            Some((sub, var)) => {
                if sub.is_empty() {
                    return Err(ConfigOverrideParseError::EmptySubsection);
                }
                if sub.chars().any(char::is_control) {
                    return Err(ConfigOverrideParseError::InvalidSubsectionControlChar);
                }
                (Some(sub), var)
            }
            None => (None, remainder),
        };
        validate_config_key_identifier(
            variable,
            ConfigOverrideParseError::EmptyVariable,
            ConfigOverrideParseError::InvalidVariableStart,
            ConfigOverrideParseError::InvalidVariableChar,
        )?;
        Ok(Self {
            section: section.to_ascii_lowercase(),
            subsection: subsection.map(str::to_string),
            variable: variable.to_ascii_lowercase(),
        })
    }

    /// Canonical ASCII-lowercased section name.
    pub fn section(&self) -> &str {
        &self.section
    }

    /// Exact case-sensitive subsection name, if present.
    pub fn subsection(&self) -> Option<&str> {
        self.subsection.as_deref()
    }

    /// Canonical ASCII-lowercased variable name.
    pub fn variable(&self) -> &str {
        &self.variable
    }

    /// Format the canonical key (`section.variable` or `section.subsection.variable`).
    pub fn canonical_key(&self) -> String {
        match self.subsection.as_deref() {
            Some(sub) => format!("{}.{}.{}", self.section, sub, self.variable),
            None => format!("{}.{}", self.section, self.variable),
        }
    }

    /// Check whether this key identity matches a requested dotted key string
    /// (ASCII case-insensitive section/variable, case-sensitive subsection).
    pub fn matches_key(&self, requested: &str) -> bool {
        let Some((req_section, req_subsection, req_variable)) = split_git_config_key(requested)
        else {
            return false;
        };
        self.section.eq_ignore_ascii_case(req_section)
            && self.subsection.as_deref() == req_subsection
            && self.variable.eq_ignore_ascii_case(req_variable)
    }

    /// Check whether this key identity matches a dotted key prefix under Git's
    /// case-folding rules: the section and variable portions match ASCII
    /// case-insensitively, while any subsection portion matches verbatim
    /// (case-sensitively).
    pub fn matches_prefix(&self, prefix: &str) -> bool {
        if prefix.is_empty() {
            return true;
        }
        let Some((pref_section, rest)) = prefix.split_once('.') else {
            return self
                .section
                .get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix));
        };
        if !self.section.eq_ignore_ascii_case(pref_section) {
            return false;
        }
        if rest.is_empty() {
            return true;
        }
        match self.subsection.as_deref() {
            None => self
                .variable
                .get(..rest.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(rest)),
            Some(sub) => {
                if let Some(after_sub) = rest.strip_prefix(sub) {
                    if after_sub.is_empty() {
                        return true;
                    }
                    let Some(var_prefix) = after_sub.strip_prefix('.') else {
                        return false;
                    };
                    self.variable
                        .get(..var_prefix.len())
                        .is_some_and(|head| head.eq_ignore_ascii_case(var_prefix))
                } else {
                    sub.starts_with(rest)
                }
            }
        }
    }
}

/// One validated `-c <key>[=<value>]` override entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigOverrideEntry {
    /// Raw key spelling as supplied on the command line.
    pub raw_key: String,
    /// Validated canonical key identity.
    pub identity: ConfigKeyIdentity,
    /// Verbatim value after the first `=` (empty string for present-empty or
    /// valueless; inspect [`Self::is_valueless`] or [`Self::effective_value`]
    /// to distinguish them).
    pub value: String,
    /// `true` when the `-c <key>` operand omitted `=`, matching Git's implicit
    /// `NULL` valueless config entry.
    pub is_valueless: bool,
}

impl ConfigOverrideEntry {
    /// Return `None` for a valueless `-c <key>` override and `Some(&self.value)`
    /// for an explicit `-c <key>=<value>` override (including empty `""`).
    #[inline]
    pub fn effective_value(&self) -> Option<&str> {
        (!self.is_valueless).then_some(self.value.as_str())
    }

    /// Convert this CLI override entry into a [`ConfigKvEntry`], encoding
    /// valueless overrides with [`VALUELESS_CONFIG_SENTINEL`].
    pub fn to_config_kv_entry(&self) -> ConfigKvEntry {
        ConfigKvEntry {
            key: self.raw_key.clone(),
            value: if self.is_valueless {
                VALUELESS_CONFIG_SENTINEL.to_string()
            } else {
                self.value.clone()
            },
            encrypted: false,
        }
    }

    /// Parse a single `-c` operand (`<key>=<value>` or valueless `<key>`) into
    /// a validated entry.
    ///
    /// Splits at the first `=` (if present) and checks protected-key
    /// classification BEFORE general key syntax validation so legacy internal
    /// names containing `_` (e.g. `vault.roottoken_enc`, `vault.gpg.seckey_enc`)
    /// fail closed with [`ConfigOverrideParseError::ProtectedKey`] and zero
    /// value leakage.
    pub fn parse(raw: &str) -> Result<Self, ConfigOverrideParseError> {
        let (raw_key, maybe_value) = split_cli_config_override_optional(raw);
        if is_protected_cli_override_key(raw_key) {
            return Err(ConfigOverrideParseError::ProtectedKey {
                key: raw_key.to_string(),
            });
        }
        let identity = ConfigKeyIdentity::parse(raw_key)?;
        let (value, is_valueless) = match maybe_value {
            Some(v) => (v.to_string(), false),
            None => (String::new(), true),
        };
        Ok(Self {
            raw_key: raw_key.to_string(),
            identity,
            value,
            is_valueless,
        })
    }
}

/// Immutable, ordered snapshot of CLI `-c` configuration overrides for one
/// invocation. Later entries for the same key identity win.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliConfigOverrides {
    entries: Vec<ConfigOverrideEntry>,
}

impl CliConfigOverrides {
    /// Parse an ordered sequence of raw `-c` operands into an immutable snapshot.
    pub fn parse_all<I, S>(raw_entries: I) -> Result<Self, ConfigOverrideParseError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut entries = Vec::new();
        for raw in raw_entries {
            entries.push(ConfigOverrideEntry::parse(raw.as_ref())?);
        }
        Ok(Self { entries })
    }

    /// Ordered entries in invocation order.
    pub fn entries(&self) -> &[ConfigOverrideEntry] {
        &self.entries
    }

    /// Returns `true` when no `-c` overrides were supplied.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of `-c` override entries in this snapshot.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Look up the last override matching `key` (ASCII case-insensitive
    /// section/variable, case-sensitive subsection).
    pub fn get_last(&self, key: &str) -> Option<&ConfigOverrideEntry> {
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.identity.matches_key(key))
    }

    /// Iterate over all overrides matching `key` in invocation (argv) order
    /// (ASCII case-insensitive section/variable, case-sensitive subsection).
    pub fn get_all<'a>(
        &'a self,
        key: &'a str,
    ) -> impl Iterator<Item = &'a ConfigOverrideEntry> + 'a {
        self.entries
            .iter()
            .filter(move |entry| entry.identity.matches_key(key))
    }

    /// Iterate over all overrides matching `prefix` in invocation (argv) order
    /// (ASCII case-insensitive section/variable, case-sensitive subsection).
    pub fn get_by_prefix<'a>(
        &'a self,
        prefix: &'a str,
    ) -> impl Iterator<Item = &'a ConfigOverrideEntry> + 'a {
        self.entries
            .iter()
            .filter(move |entry| entry.identity.matches_prefix(prefix))
    }
}

struct CliConfigOverrideLeaseState {
    revoked: std::sync::atomic::AtomicBool,
    snapshot: std::sync::RwLock<Option<Arc<CliConfigOverrides>>>,
    notify: tokio::sync::Notify,
}

/// Revocable, invocation-scoped lease for CLI `-c` configuration overrides
/// (ADR-CFG-02, CO-13, CO-20, CO-34).
///
/// Bound strictly via Tokio task-local storage (with NO process-global
/// fallback):
/// - Unbound direct library readers, pre-lock workers, and spawned tasks/threads
///   that do not explicitly capture and rebind a lease see `None`.
/// - Authorized workers (`tokio::spawn`, `tokio::task::spawn_blocking`, or
///   synchronous `std::thread`) explicitly capture the active lease via
///   [`capture_cli_config_override_lease`] and rebind it via
///   [`with_cli_config_override_lease`] or [`with_cli_config_override_lease_sync`].
/// - When the owning CLI invocation exits, returns an error, panics, or its
///   future is cancelled (dropped), the lease is immediately revoked: subsequent
///   lookups through any rebound worker return `None`, the snapshot reference is
///   dropped, and [`Self::revoked`] wakes waiting workers for controlled shutdown
///   so strings copied before cancellation are neither written nor emitted.
#[derive(Clone)]
pub struct CliConfigOverrideLease {
    state: Arc<CliConfigOverrideLeaseState>,
}

impl std::fmt::Debug for CliConfigOverrideLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CliConfigOverrideLease")
            .field("revoked", &self.is_revoked())
            .finish()
    }
}

impl CliConfigOverrideLease {
    /// Create an active lease carrying `overrides`.
    pub fn new(overrides: Arc<CliConfigOverrides>) -> Self {
        Self {
            state: Arc::new(CliConfigOverrideLeaseState {
                revoked: std::sync::atomic::AtomicBool::new(false),
                snapshot: std::sync::RwLock::new(Some(overrides)),
                notify: tokio::sync::Notify::new(),
            }),
        }
    }

    /// Create an already-revoked empty lease used to explicitly shield a child
    /// scope (such as a pre-lock worker or an invocation without `-c`) from
    /// inheriting any outer task-local binding.
    pub fn revoked_empty() -> Self {
        Self {
            state: Arc::new(CliConfigOverrideLeaseState {
                revoked: std::sync::atomic::AtomicBool::new(true),
                snapshot: std::sync::RwLock::new(None),
                notify: tokio::sync::Notify::new(),
            }),
        }
    }

    /// Revoke this lease immediately, dropping the underlying snapshot and
    /// waking all tasks awaiting [`Self::revoked`].
    pub fn revoke(&self) {
        if !self
            .state
            .revoked
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            match self.state.snapshot.write() {
                Ok(mut guard) => {
                    let _ = guard.take();
                }
                Err(poison) => {
                    let _ = poison.into_inner().take();
                }
            }
            self.state.notify.notify_waiters();
        }
    }

    /// Returns `true` once the owning invocation has finished, panicked, or
    /// been cancelled.
    pub fn is_revoked(&self) -> bool {
        self.state
            .revoked
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Resolves as soon as this lease is revoked (returns immediately if
    /// already revoked).
    pub async fn revoked(&self) {
        if self.is_revoked() {
            return;
        }
        let notified = self.state.notify.notified();
        if self.is_revoked() {
            return;
        }
        notified.await;
    }

    /// Return the active [`CliConfigOverrides`] snapshot if this lease has not
    /// been revoked.
    pub fn snapshot(&self) -> Option<Arc<CliConfigOverrides>> {
        if self.is_revoked() {
            return None;
        }
        match self.state.snapshot.read() {
            Ok(guard) => guard.as_ref().map(Arc::clone),
            Err(poison) => poison.into_inner().as_ref().map(Arc::clone),
        }
    }

    /// Execute `op` only while this lease remains active, preventing workers
    /// that copied plain strings prior to cancellation from persisting state or
    /// emitting output after revocation (CO-20, CO-34).
    pub fn run_if_active<T>(&self, op: impl FnOnce() -> T) -> Option<T> {
        if self.is_revoked() {
            return None;
        }
        Some(op())
    }
}

struct CliConfigOverrideLeaseGuard {
    lease: CliConfigOverrideLease,
}

impl Drop for CliConfigOverrideLeaseGuard {
    fn drop(&mut self) {
        self.lease.revoke();
    }
}

tokio::task_local! {
    static CLI_CONFIG_OVERRIDE_LEASE: CliConfigOverrideLease;
}

/// Bind an invocation-scoped, revocable [`CliConfigOverrides`] lease for the
/// duration of `fut`.
///
/// Strictly task-local with NO process-global fallback: concurrent tasks each
/// see only their own snapshot, unbound callers and newly spawned tasks see
/// `None`, and the lease is atomically revoked on return, error, panic, or
/// future cancellation — immediately invalidating any worker clones as well.
pub async fn with_cli_config_overrides<F, T>(overrides: Arc<CliConfigOverrides>, fut: F) -> T
where
    F: Future<Output = T>,
{
    let lease = CliConfigOverrideLease::new(overrides);
    let _revoke_on_drop = CliConfigOverrideLeaseGuard {
        lease: lease.clone(),
    };
    CLI_CONFIG_OVERRIDE_LEASE.scope(lease, fut).await
}

/// Capture a clone of the current task's active [`CliConfigOverrideLease`] for
/// explicit propagation to an authorized worker (`tokio::spawn`,
/// `spawn_blocking`, or `std::thread`).
///
/// Returns `None` when no lease is bound or the active lease has already been
/// revoked.
pub fn capture_cli_config_override_lease() -> Option<CliConfigOverrideLease> {
    CLI_CONFIG_OVERRIDE_LEASE
        .try_with(|lease| (!lease.is_revoked()).then(|| lease.clone()))
        .ok()
        .flatten()
}

/// Rebind an explicitly captured [`CliConfigOverrideLease`] for an async
/// worker future. Passing `None` installs an explicitly revoked empty scope so
/// nested calls never inherit an outer invocation's overrides.
pub async fn with_cli_config_override_lease<F, T>(
    lease: Option<CliConfigOverrideLease>,
    fut: F,
) -> T
where
    F: Future<Output = T>,
{
    let bound = lease.unwrap_or_else(CliConfigOverrideLease::revoked_empty);
    CLI_CONFIG_OVERRIDE_LEASE.scope(bound, fut).await
}

/// Rebind an explicitly captured [`CliConfigOverrideLease`] on a synchronous
/// worker (`tokio::task::spawn_blocking` or `std::thread`). Passing `None`
/// installs an explicitly revoked empty scope.
pub fn with_cli_config_override_lease_sync<F, T>(lease: Option<CliConfigOverrideLease>, op: F) -> T
where
    F: FnOnce() -> T,
{
    let bound = lease.unwrap_or_else(CliConfigOverrideLease::revoked_empty);
    CLI_CONFIG_OVERRIDE_LEASE.sync_scope(bound, op)
}

/// Spawn an authorized Tokio task with the current revocable
/// [`CliConfigOverrideLease`] explicitly rebound.
pub fn spawn_with_cli_config_override_lease<F, T>(fut: F) -> tokio::task::JoinHandle<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let lease = capture_cli_config_override_lease();
    tokio::spawn(with_cli_config_override_lease(lease, fut))
}

/// Spawn an authorized Tokio blocking worker with the current revocable
/// [`CliConfigOverrideLease`] explicitly rebound.
pub fn spawn_blocking_with_cli_config_override_lease<F, T>(op: F) -> tokio::task::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let lease = capture_cli_config_override_lease();
    tokio::task::spawn_blocking(move || with_cli_config_override_lease_sync(lease, op))
}

/// Spawn an authorized `std::thread` with the current revocable
/// [`CliConfigOverrideLease`] explicitly rebound.
pub fn spawn_thread_with_cli_config_override_lease<F, T>(op: F) -> std::thread::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let lease = capture_cli_config_override_lease();
    std::thread::spawn(move || with_cli_config_override_lease_sync(lease, op))
}

/// Return the active invocation's CLI `-c` overrides snapshot, if an active
/// (non-revoked) lease is bound on the current task or sync scope.
pub fn current_cli_config_overrides() -> Option<Arc<CliConfigOverrides>> {
    CLI_CONFIG_OVERRIDE_LEASE
        .try_with(CliConfigOverrideLease::snapshot)
        .ok()
        .flatten()
}

/// Look up the last active CLI `-c` override matching `key` on the current task.
pub fn current_cli_config_override_last(key: &str) -> Option<ConfigOverrideEntry> {
    current_cli_config_overrides().and_then(|overrides| overrides.get_last(key).cloned())
}

/// Return all active CLI `-c` overrides matching `key` in argv order on the
/// current task.
pub fn current_cli_config_override_all(key: &str) -> Vec<ConfigOverrideEntry> {
    current_cli_config_overrides()
        .map(|overrides| overrides.get_all(key).cloned().collect())
        .unwrap_or_default()
}

#[cfg(debug_assertions)]
tokio::task_local! {
    static PERSISTENT_CONFIG_OPEN_OBSERVER: Arc<std::sync::atomic::AtomicUsize>;
}

/// Debug-only task-local observer counting persistent configuration database
/// open/query attempts within `fut` (used by CO-14 `cfg14_no_persistent_open`).
#[cfg(debug_assertions)]
pub async fn with_persistent_config_open_observer<F, T>(fut: F) -> (T, usize)
where
    F: Future<Output = T>,
{
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let out = PERSISTENT_CONFIG_OPEN_OBSERVER
        .scope(Arc::clone(&counter), fut)
        .await;
    (out, counter.load(std::sync::atomic::Ordering::SeqCst))
}

#[inline]
fn record_persistent_config_open() {
    #[cfg(debug_assertions)]
    let _ = PERSISTENT_CONFIG_OPEN_OBSERVER.try_with(|counter| {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
}

/// Append active task-local CLI `-c` overrides to `entries` in argv order.
///
/// When `prefix` is `Some(prefix)`, only overrides matching `prefix` (ASCII
/// case-insensitive section/variable, case-sensitive subsection) are appended.
/// Emitted entries carry canonical keys (`section[.subsection].variable` with
/// lowercased section/variable and verbatim subsection) and `encrypted: false`,
/// matching persisted multi-value evaluation order (persisted first, CLI last).
fn append_cli_config_overrides(entries: &mut Vec<ConfigKvEntry>, prefix: Option<&str>) {
    let Some(overrides) = current_cli_config_overrides() else {
        return;
    };
    if overrides.is_empty() {
        return;
    }
    let push_entry = |entries: &mut Vec<ConfigKvEntry>, entry: &ConfigOverrideEntry| {
        entries.push(ConfigKvEntry {
            key: entry.identity.canonical_key(),
            value: entry.value.clone(),
            encrypted: false,
        });
    };
    match prefix {
        Some(prefix) => {
            for entry in overrides.get_by_prefix(prefix) {
                push_entry(entries, entry);
            }
        }
        None => {
            for entry in overrides.entries() {
                push_entry(entries, entry);
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Bounded Git INI parsing, `include.path` / `includeIf.*` evaluation (`GIC-02`),
// prefix cascade reading (`trailer.*`), and Git-layout `[alias]` fallback (`GIC-15`)
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum nested config include depth, matching Git's `MAX_INCLUDE_DEPTH` (`config.c`).
pub const MAX_CONFIG_INCLUDE_DEPTH: usize = 10;

/// Maximum byte size accepted when reading an included or Git-layout INI config file.
pub const MAX_CONFIG_INCLUDE_BYTES: u64 = 1024 * 1024;

/// Context used when evaluating conditional `includeIf.<condition>.path` directives.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigIncludeContext {
    /// Current local branch name (short name without `refs/heads/`), if HEAD is
    /// on a branch rather than detached.
    pub branch: Option<String>,
    /// Storage/HEAD resolution error recorded when reading the repository's
    /// current branch failed. Surfaced fail-closed whenever an
    /// `includeIf.onbranch:*` directive is evaluated so storage corruption is
    /// never silently treated as "no branch".
    pub branch_error: Option<String>,
    /// Current repository git/storage directory path, if inside a repository.
    pub git_dir: Option<PathBuf>,
}

/// One expanded configuration entry originating either directly from CLI `-c`
/// or from a file included via `include.path` / `includeIf.*.path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedCliConfigEntry {
    /// Raw key spelling (`section[.subsection].variable`).
    pub raw_key: String,
    /// Canonical key identity.
    pub identity: ConfigKeyIdentity,
    /// Value string (empty when `is_valueless == true`; use
    /// [`Self::to_config_kv_entry`] to preserve [`VALUELESS_CONFIG_SENTINEL`]).
    pub value: String,
    /// `true` when the entry had no `=` value assignment.
    pub is_valueless: bool,
    /// `None` when specified directly on the command line (`-c`), or
    /// `Some(path)` when loaded from an included INI file.
    pub origin_file: Option<PathBuf>,
}

impl ExpandedCliConfigEntry {
    /// Convert this entry into a [`ConfigKvEntry`], encoding valueless entries
    /// with [`VALUELESS_CONFIG_SENTINEL`].
    pub fn to_config_kv_entry(&self) -> ConfigKvEntry {
        ConfigKvEntry {
            key: self.identity.canonical_key(),
            value: if self.is_valueless {
                VALUELESS_CONFIG_SENTINEL.to_string()
            } else {
                self.value.clone()
            },
            encrypted: false,
        }
    }
}

fn cli_overrides_contain_includes(overrides: &CliConfigOverrides) -> bool {
    overrides.entries().iter().any(|entry| {
        let sec = entry.identity.section();
        (sec == "include" || sec == "includeif") && entry.identity.variable() == "path"
    })
}

fn expand_tilde_path(raw: &str) -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .or_else(crate::utils::util::home_dir);
    crate::utils::util::expand_tilde_with_home(raw, home.as_deref())
}

fn normalize_slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn is_windows_absolute_gitdir_pattern(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\'))
        || pattern.starts_with(r"\\")
}

#[cfg(windows)]
fn normalize_windows_gitdir_drive_letter(value: &str) -> String {
    let mut chars = value.chars();
    match (chars.next(), chars.next()) {
        (Some(drive), Some(':')) if drive.is_ascii_alphabetic() => {
            let mut normalized = String::with_capacity(value.len());
            normalized.push(drive.to_ascii_uppercase());
            normalized.push(':');
            normalized.push_str(chars.as_str());
            normalized
        }
        _ => value.to_string(),
    }
}

/// Git-compatible pathname wildmatch supporting `*` (non-slash), `?`
/// (non-slash), `**` (cross-slash), `[...]` character classes, and `\` escapes.
fn git_wildmatch(pattern: &str, text: &str, case_insensitive: bool) -> bool {
    let p_chars: Vec<char> = if case_insensitive {
        pattern.to_ascii_lowercase().chars().collect()
    } else {
        pattern.chars().collect()
    };
    let t_chars: Vec<char> = if case_insensitive {
        text.to_ascii_lowercase().chars().collect()
    } else {
        text.chars().collect()
    };
    wildmatch_inner(&p_chars, &t_chars)
}

fn wildmatch_inner(pat: &[char], text: &[char]) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;

    while pi < pat.len() {
        match pat[pi] {
            '*' => {
                // Check for `**` (matches across `/`).
                if pi + 1 < pat.len() && pat[pi + 1] == '*' {
                    while pi < pat.len() && pat[pi] == '*' {
                        pi += 1;
                    }
                    // `**/` matches zero or more path segments.
                    if pi < pat.len() && pat[pi] == '/' {
                        if wildmatch_inner(&pat[pi + 1..], &text[ti..]) {
                            return true;
                        }
                        for split in ti..text.len() {
                            if text[split] == '/'
                                && wildmatch_inner(&pat[pi + 1..], &text[split + 1..])
                            {
                                return true;
                            }
                        }
                        return false;
                    }
                    if pi == pat.len() {
                        return true;
                    }
                    for split in ti..=text.len() {
                        if wildmatch_inner(&pat[pi..], &text[split..]) {
                            return true;
                        }
                    }
                    return false;
                }
                // Single `*`: collapse consecutive single stars and never cross `/`.
                while pi < pat.len() && pat[pi] == '*' {
                    pi += 1;
                }
                let mut split = ti;
                loop {
                    if wildmatch_inner(&pat[pi..], &text[split..]) {
                        return true;
                    }
                    if split == text.len() || text[split] == '/' {
                        break;
                    }
                    split += 1;
                }
                return false;
            }
            '?' => {
                if ti == text.len() || text[ti] == '/' {
                    return false;
                }
                pi += 1;
                ti += 1;
            }
            '\\' => {
                pi += 1;
                if pi == pat.len() || ti == text.len() || pat[pi] != text[ti] {
                    return false;
                }
                pi += 1;
                ti += 1;
            }
            '[' => {
                if ti == text.len() || text[ti] == '/' {
                    return false;
                }
                let Some((matched, next_pi)) = match_char_class(&pat[pi + 1..], text[ti]) else {
                    // Malformed bracket: treat `[` literally.
                    if pat[pi] != text[ti] {
                        return false;
                    }
                    pi += 1;
                    ti += 1;
                    continue;
                };
                if !matched {
                    return false;
                }
                pi = pi + 1 + next_pi;
                ti += 1;
            }
            ch => {
                if ti == text.len() || ch != text[ti] {
                    return false;
                }
                pi += 1;
                ti += 1;
            }
        }
    }
    ti == text.len()
}

fn match_char_class(rest: &[char], target: char) -> Option<(bool, usize)> {
    let mut i = 0usize;
    let negated = matches!(rest.first(), Some('!' | '^'));
    if negated {
        i += 1;
    }
    let mut matched = false;
    let start = i;
    while i < rest.len() {
        if rest[i] == ']' && i > start {
            return Some((if negated { !matched } else { matched }, i + 1));
        }
        let ch = if rest[i] == '\\' && i + 1 < rest.len() {
            i += 1;
            rest[i]
        } else {
            rest[i]
        };
        if i + 2 < rest.len() && rest[i + 1] == '-' && rest[i + 2] != ']' {
            let end_ch = if rest[i + 2] == '\\' && i + 3 < rest.len() {
                i += 3;
                rest[i]
            } else {
                i += 2;
                rest[i]
            };
            if ch <= target && target <= end_ch {
                matched = true;
            }
        } else if ch == target {
            matched = true;
        }
        i += 1;
    }
    None
}

fn matches_include_if_condition(
    condition: &str,
    ctx: &ConfigIncludeContext,
    base_dir: Option<&Path>,
) -> Result<bool> {
    matches_include_if_condition_inner(condition, ctx, base_dir, false)
}

fn matches_include_if_condition_inner(
    condition: &str,
    ctx: &ConfigIncludeContext,
    base_dir: Option<&Path>,
    fail_on_unknown: bool,
) -> Result<bool> {
    if let Some(raw_pattern) = condition.strip_prefix("onbranch:") {
        if let Some(err) = ctx.branch_error.as_deref() {
            return Err(anyhow!("failed to evaluate includeIf.{condition}: {err}"));
        }
        let Some(branch) = ctx.branch.as_deref() else {
            return Ok(false);
        };
        let pattern = if raw_pattern.ends_with('/') {
            format!("{raw_pattern}**")
        } else {
            raw_pattern.to_string()
        };
        return Ok(git_wildmatch(&pattern, branch, false));
    }

    let (raw_pattern, case_insensitive) = if let Some(pat) = condition.strip_prefix("gitdir:") {
        (pat, false)
    } else if let Some(pat) = condition.strip_prefix("gitdir/i:") {
        (pat, true)
    } else if fail_on_unknown {
        return Err(anyhow!(
            "unsupported includeIf condition '{condition}' in security-sensitive config lookup"
        ));
    } else {
        // Forward-compatible: unknown includeIf conditions evaluate to false.
        return Ok(false);
    };

    let Some(git_dir) = ctx.git_dir.as_deref() else {
        if let Some(err) = ctx.branch_error.as_deref() {
            return Err(anyhow!("failed to evaluate includeIf.{condition}: {err}"));
        }
        return Ok(false);
    };
    let mut pattern = if raw_pattern.starts_with("~/") || raw_pattern.starts_with("~\\") {
        let expanded = expand_tilde_path(raw_pattern);
        normalize_slashes(&expanded)
    } else if let Some(rest) = raw_pattern.strip_prefix("./") {
        let Some(dir) = base_dir else {
            return Ok(false);
        };
        normalize_slashes(&dir.join(rest))
    } else if raw_pattern.starts_with('/')
        || (cfg!(windows) && is_windows_absolute_gitdir_pattern(raw_pattern))
    {
        if is_windows_absolute_gitdir_pattern(raw_pattern) {
            raw_pattern.replace('\\', "/")
        } else {
            raw_pattern.to_string()
        }
    } else if cfg!(windows) && raw_pattern.starts_with('\\') {
        raw_pattern.replace('\\', "/")
    } else {
        format!("**/{raw_pattern}")
    };
    if pattern.ends_with('/') {
        pattern.push_str("**");
    }

    let normalized_git_dir = crate::utils::util::normalize_canonical_path(git_dir.to_path_buf());
    let mut candidates = vec![normalize_slashes(&normalized_git_dir)];
    if let Ok(canon) = std::fs::canonicalize(&normalized_git_dir) {
        let canon = crate::utils::util::normalize_canonical_path(canon);
        let canon_str = normalize_slashes(&canon);
        if !candidates.contains(&canon_str) {
            candidates.push(canon_str);
        }
    }
    #[cfg(windows)]
    {
        pattern = normalize_windows_gitdir_drive_letter(&pattern);
        for candidate in &mut candidates {
            *candidate = normalize_windows_gitdir_drive_letter(candidate);
        }
    }
    Ok(candidates
        .iter()
        .any(|cand| git_wildmatch(&pattern, cand, case_insensitive)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedIniEntry {
    raw_key: String,
    identity: ConfigKeyIdentity,
    value: String,
    is_valueless: bool,
}

fn bad_config_line_err(path: &Path, line_no: usize) -> anyhow::Error {
    anyhow!(
        "fatal: bad config line {line_no} in file {}",
        path.display()
    )
}

/// Strictly parse Git INI config file contents, returning
/// `fatal: bad config line <N> in file <path>` on any syntax error.
fn parse_git_ini_text_strict(text: &str, path: &Path) -> Result<Vec<ParsedIniEntry>> {
    let raw_lines: Vec<&str> = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let mut entries = Vec::new();
    let mut current_section: Option<(String, Option<String>)> = None;
    let mut line_idx = 0usize;

    while line_idx < raw_lines.len() {
        let line_no = line_idx + 1;
        let mut rest = raw_lines[line_idx].trim_start_matches([' ', '\t']);
        line_idx += 1;

        // Strip UTF-8 BOM on line 1 if present.
        if line_no == 1
            && let Some(stripped) = rest.strip_prefix('\u{feff}')
        {
            rest = stripped.trim_start_matches([' ', '\t']);
        }

        while !rest.is_empty() {
            if rest.starts_with('#') || rest.starts_with(';') {
                break;
            }
            if rest.starts_with('[') {
                let (sec, sub, after_bracket) = parse_ini_section_header(rest, path, line_no)?;
                current_section = Some((sec, sub));
                rest = after_bracket.trim_start_matches([' ', '\t']);
                continue;
            }

            let Some((ref section, ref subsection)) = current_section else {
                return Err(bad_config_line_err(path, line_no));
            };

            // Parse variable name: `[A-Za-z][A-Za-z0-9-]*`.
            let bytes = rest.as_bytes();
            if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
                return Err(bad_config_line_err(path, line_no));
            }
            let mut var_end = 1usize;
            while var_end < bytes.len()
                && (bytes[var_end].is_ascii_alphanumeric() || bytes[var_end] == b'-')
            {
                var_end += 1;
            }
            let variable = &rest[..var_end];
            let after_var = rest[var_end..].trim_start_matches([' ', '\t']);

            let (value, is_valueless) = if after_var.is_empty()
                || after_var.starts_with('#')
                || after_var.starts_with(';')
            {
                (String::new(), true)
            } else if let Some(val_part) = after_var.strip_prefix('=') {
                let parsed = parse_ini_value(val_part, &raw_lines, &mut line_idx, path, line_no)?;
                (parsed, false)
            } else {
                return Err(bad_config_line_err(path, line_no));
            };

            let raw_key = match subsection.as_deref() {
                Some(sub) => format!("{section}.{sub}.{variable}"),
                None => format!("{section}.{variable}"),
            };
            let identity = ConfigKeyIdentity::parse(&raw_key)
                .map_err(|_| bad_config_line_err(path, line_no))?;
            entries.push(ParsedIniEntry {
                raw_key,
                identity,
                value,
                is_valueless,
            });
            break;
        }
    }

    Ok(entries)
}

fn parse_ini_section_header<'a>(
    line: &'a str,
    path: &Path,
    line_no: usize,
) -> Result<(String, Option<String>, &'a str)> {
    let bytes = line.as_bytes();
    if bytes.first() != Some(&b'[') {
        return Err(bad_config_line_err(path, line_no));
    }
    let mut i = 1usize;
    let sec_start = i;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'.')
    {
        i += 1;
    }
    let sec_raw = &line[sec_start..i];
    if sec_raw.is_empty() {
        return Err(bad_config_line_err(path, line_no));
    }

    if i < bytes.len() && bytes[i] == b']' {
        if let Some((sec, sub)) = sec_raw.split_once('.') {
            if sec.is_empty() || sub.is_empty() {
                return Err(bad_config_line_err(path, line_no));
            }
            return Ok((sec.to_string(), Some(sub.to_string()), &line[i + 1..]));
        }
        return Ok((sec_raw.to_string(), None, &line[i + 1..]));
    }

    // Must be whitespace followed by `"subsection"]`
    if i >= bytes.len() || !matches!(bytes[i], b' ' | b'\t') {
        return Err(bad_config_line_err(path, line_no));
    }
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'"' {
        return Err(bad_config_line_err(path, line_no));
    }
    i += 1;
    let mut sub = String::new();
    let mut chars = line[i..].char_indices();
    let mut closed = false;
    let mut end_rel = 0usize;
    while let Some((rel, ch)) = chars.next() {
        match ch {
            '"' => {
                closed = true;
                end_rel = rel + 1;
                break;
            }
            '\\' => {
                let Some((_, escaped)) = chars.next() else {
                    return Err(bad_config_line_err(path, line_no));
                };
                sub.push(escaped);
            }
            c if c.is_control() => return Err(bad_config_line_err(path, line_no)),
            c => sub.push(c),
        }
    }
    if !closed {
        return Err(bad_config_line_err(path, line_no));
    }
    let after_quote = &line[i + end_rel..];
    let Some(after_bracket) = after_quote.strip_prefix(']') else {
        return Err(bad_config_line_err(path, line_no));
    };
    if sec_raw.contains('.') {
        return Err(bad_config_line_err(path, line_no));
    }
    Ok((sec_raw.to_string(), Some(sub), after_bracket))
}

fn parse_ini_value(
    first_chunk: &str,
    raw_lines: &[&str],
    line_idx: &mut usize,
    path: &Path,
    start_line_no: usize,
) -> Result<String> {
    let mut out = String::new();
    let mut in_quotes = false;
    let mut pending_ws = String::new();
    let mut seen_non_ws = false;
    let mut chunk = first_chunk;
    let mut current_line_no = start_line_no;

    loop {
        let mut chars = chunk.chars().peekable();
        let mut continued = false;
        while let Some(ch) = chars.next() {
            if !in_quotes {
                match ch {
                    '#' | ';' => {
                        // Comment terminates the value.
                        return Ok(out);
                    }
                    ' ' | '\t' => {
                        if seen_non_ws {
                            pending_ws.push(ch);
                        }
                    }
                    '"' => {
                        if !pending_ws.is_empty() {
                            out.push_str(&pending_ws);
                            pending_ws.clear();
                        }
                        in_quotes = true;
                        seen_non_ws = true;
                    }
                    '\\' => match chars.next() {
                        None => {
                            // Line continuation.
                            continued = true;
                            break;
                        }
                        Some(esc) => {
                            if !pending_ws.is_empty() {
                                out.push_str(&pending_ws);
                                pending_ws.clear();
                            }
                            seen_non_ws = true;
                            push_ini_escape(&mut out, esc, path, current_line_no)?;
                        }
                    },
                    other => {
                        if !pending_ws.is_empty() {
                            out.push_str(&pending_ws);
                            pending_ws.clear();
                        }
                        seen_non_ws = true;
                        out.push(other);
                    }
                }
            } else {
                match ch {
                    '"' => {
                        in_quotes = false;
                    }
                    '\\' => match chars.next() {
                        None => {
                            continued = true;
                            break;
                        }
                        Some(esc) => {
                            push_ini_escape(&mut out, esc, path, current_line_no)?;
                        }
                    },
                    other => {
                        out.push(other);
                    }
                }
            }
        }

        if continued {
            if *line_idx >= raw_lines.len() {
                if in_quotes {
                    return Err(bad_config_line_err(path, current_line_no));
                }
                return Ok(out);
            }
            chunk = raw_lines[*line_idx];
            *line_idx += 1;
            current_line_no = *line_idx;
            continue;
        }

        if in_quotes {
            return Err(bad_config_line_err(path, current_line_no));
        }
        return Ok(out);
    }
}

fn push_ini_escape(out: &mut String, esc: char, path: &Path, line_no: usize) -> Result<()> {
    match esc {
        '\\' => out.push('\\'),
        '"' => out.push('"'),
        'n' => out.push('\n'),
        't' => out.push('\t'),
        'b' => out.push('\u{0008}'),
        _ => return Err(bad_config_line_err(path, line_no)),
    }
    Ok(())
}

/// Read an included or Git-layout INI config file with bounded size and
/// fail-closed symlink/non-regular-file/read-error semantics.
///
/// Returns `Ok(None)` ONLY when the target path itself does not exist
/// (`NotFound` on `symlink_metadata`, matching Git's missing-include behavior).
/// Valid or dangling symlinks, symlink loops (`ELOOP`), FIFOs, sockets,
/// devices, directories, oversized files, and permission/IO errors all fail
/// closed with `Err`.
fn read_bounded_ini_file(path: &Path) -> Result<Option<(PathBuf, String)>> {
    Ok(
        read_bounded_ini_file_with_limit(path, MAX_CONFIG_INCLUDE_BYTES)?
            .map(|(canonical, text, _)| (canonical, text)),
    )
}

fn read_bounded_ini_file_with_limit(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<(PathBuf, String, u64)>> {
    use std::io::Read;

    let lmeta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(anyhow!(
                "unable to access config file '{}': {err}",
                path.display()
            ));
        }
    };

    // Fail closed on ALL symlinks (valid or dangling) and non-regular files.
    if lmeta.file_type().is_symlink() {
        return Err(anyhow!(
            "refusing symlink config include '{}'",
            path.display()
        ));
    }
    if !lmeta.is_file() {
        return Err(anyhow!(
            "config include '{}' is not a regular file",
            path.display()
        ));
    }
    if lmeta.len() > max_bytes {
        return Err(anyhow!(
            "config file '{}' exceeds maximum supported size of {max_bytes} bytes",
            path.display()
        ));
    }

    #[cfg(unix)]
    let file = {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .map_err(|err| {
                if err.raw_os_error() == Some(libc::ELOOP) {
                    anyhow!("refusing symlink config include '{}'", path.display())
                } else {
                    anyhow!("unable to read config file '{}': {err}", path.display())
                }
            })?;
        let fmeta = file
            .metadata()
            .map_err(|err| anyhow!("unable to inspect config file '{}': {err}", path.display()))?;
        if !fmeta.is_file() {
            return Err(anyhow!(
                "config include '{}' is not a regular file",
                path.display()
            ));
        }
        if fmeta.len() > max_bytes {
            return Err(anyhow!(
                "config file '{}' exceeds maximum supported size of {max_bytes} bytes",
                path.display()
            ));
        }
        let fd = file.as_raw_fd();
        // SAFETY: `fcntl(F_GETFL/F_SETFL)` on a live owned descriptor has
        // well-defined POSIX semantics and clears `O_NONBLOCK` after confirming
        // the descriptor refers to a regular file (never a FIFO or symlink).
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(anyhow!(
                "unable to read config file '{}': {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        if (flags & libc::O_NONBLOCK) != 0
            && unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0
        {
            return Err(anyhow!(
                "unable to read config file '{}': {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        file
    };
    #[cfg(windows)]
    let (file, canonical) = {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|err| anyhow!("unable to read config file '{}': {err}", path.display()))?;
        let fmeta = file
            .metadata()
            .map_err(|err| anyhow!("unable to inspect config file '{}': {err}", path.display()))?;
        if (fmeta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(anyhow!(
                "refusing symlink config include '{}'",
                path.display()
            ));
        }
        if !fmeta.is_file() {
            return Err(anyhow!(
                "config include '{}' is not a regular file",
                path.display()
            ));
        }
        if fmeta.len() > max_bytes {
            return Err(anyhow!(
                "config file '{}' exceeds maximum supported size of {max_bytes} bytes",
                path.display()
            ));
        }
        let canonical = crate::utils::windows_fs::handle_path(&file)
            .map_err(|err| anyhow!("unable to resolve config file '{}': {err}", path.display()))?;
        (file, canonical)
    };
    #[cfg(not(any(unix, windows)))]
    let (file, canonical): (std::fs::File, PathBuf) = {
        return Err(anyhow!(
            "no-follow config include open is unsupported on this platform for '{}'",
            path.display()
        ));
    };
    #[cfg(unix)]
    let canonical = std::fs::canonicalize(path)
        .map_err(|err| anyhow!("unable to resolve config file '{}': {err}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| anyhow!("unable to read config file '{}': {err}", path.display()))?;
    let byte_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if byte_len > max_bytes {
        return Err(anyhow!(
            "config file '{}' exceeds maximum supported size of {max_bytes} bytes",
            path.display()
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = crate::utils::util::strip_utf8_bom_str(&text).to_string();
    Ok(Some((canonical, text, byte_len)))
}

fn resolve_include_target_path(raw: &str, base_dir: Option<&Path>) -> Result<PathBuf> {
    if raw.is_empty() {
        return Err(anyhow!("fatal: empty include path"));
    }
    if raw == "~" || raw.starts_with("~/") {
        return Ok(expand_tilde_path(raw));
    }
    let candidate = PathBuf::from(raw);
    if candidate.is_absolute() {
        return Ok(candidate);
    }
    match base_dir {
        Some(dir) => Ok(dir.join(candidate)),
        None => Err(anyhow!(
            "error: relative config includes must come from files\nfatal: unable to parse command-line config"
        )),
    }
}

struct IncludeEvalState<'a> {
    ctx: &'a ConfigIncludeContext,
    active_stack: Vec<PathBuf>,
    out: Vec<ExpandedCliConfigEntry>,
    remaining_bytes: Option<u64>,
    fail_on_unknown_include_if: bool,
}

fn evaluate_include_file_recursive(
    target_path: &Path,
    from_path: Option<&Path>,
    ctx: &ConfigIncludeContext,
    depth: usize,
    active_stack: &mut Vec<PathBuf>,
    out: &mut Vec<ExpandedCliConfigEntry>,
) -> Result<()> {
    let mut state = IncludeEvalState {
        ctx,
        active_stack: std::mem::take(active_stack),
        out: std::mem::take(out),
        remaining_bytes: None,
        fail_on_unknown_include_if: false,
    };
    let res = evaluate_include_file_recursive_with_state(&mut state, target_path, from_path, depth);
    *active_stack = state.active_stack;
    *out = state.out;
    res
}

fn evaluate_include_file_recursive_with_state(
    state: &mut IncludeEvalState<'_>,
    target_path: &Path,
    from_path: Option<&Path>,
    depth: usize,
) -> Result<()> {
    if depth >= MAX_CONFIG_INCLUDE_DEPTH {
        let from_desc = from_path
            .map(|p| format!("\nfrom\n\t{}", p.display()))
            .unwrap_or_default();
        return Err(anyhow!(
            "fatal: exceeded maximum include depth ({MAX_CONFIG_INCLUDE_DEPTH}) while including\n\t{}{from_desc}\nThis might be due to circular includes.",
            target_path.display()
        ));
    }

    let file_limit = match state.remaining_bytes {
        Some(0) => {
            return Err(anyhow!(
                "config file tree exceeds aggregate byte budget while reading '{}'",
                target_path.display()
            ));
        }
        Some(rem) => rem.min(MAX_CONFIG_INCLUDE_BYTES),
        None => MAX_CONFIG_INCLUDE_BYTES,
    };

    let Some((canonical, text, byte_len)) =
        read_bounded_ini_file_with_limit(target_path, file_limit)?
    else {
        return Ok(());
    };
    if let Some(rem) = state.remaining_bytes.as_mut() {
        *rem = rem.saturating_sub(byte_len);
    }

    if state.active_stack.contains(&canonical) {
        let from_desc = from_path
            .map(|p| format!("\nfrom\n\t{}", p.display()))
            .unwrap_or_default();
        return Err(anyhow!(
            "fatal: exceeded maximum include depth ({MAX_CONFIG_INCLUDE_DEPTH}) while including\n\t{}{from_desc}\nThis might be due to circular includes.",
            target_path.display()
        ));
    }

    let parsed = parse_git_ini_text_strict(&text, target_path)?;
    let next_base = target_path.parent();
    state.active_stack.push(canonical);
    let result = (|| -> Result<()> {
        for item in parsed {
            let is_include = item.identity.section() == "include"
                && item.identity.subsection().is_none()
                && item.identity.variable() == "path";
            let include_if_cond =
                if item.identity.section() == "includeif" && item.identity.variable() == "path" {
                    item.identity.subsection().map(str::to_string)
                } else {
                    None
                };
            let is_valueless = item.is_valueless;
            let raw_val = item.value.clone();
            let raw_key = item.raw_key.clone();

            state.out.push(ExpandedCliConfigEntry {
                raw_key: item.raw_key,
                identity: item.identity,
                value: item.value,
                is_valueless,
                origin_file: Some(target_path.to_path_buf()),
            });

            let should_follow = if is_include {
                true
            } else if let Some(ref cond) = include_if_cond {
                matches_include_if_condition_inner(
                    cond,
                    state.ctx,
                    next_base,
                    state.fail_on_unknown_include_if,
                )?
            } else {
                false
            };
            if should_follow {
                if is_valueless {
                    return Err(anyhow!("fatal: missing value for '{raw_key}'"));
                }
                let nested_target = resolve_include_target_path(&raw_val, next_base)?;
                evaluate_include_file_recursive_with_state(
                    state,
                    &nested_target,
                    Some(target_path),
                    depth + 1,
                )?;
            }
        }
        Ok(())
    })();
    state.active_stack.pop();
    result
}

/// Read a Git-layout configuration file and expand all `include.path` /
/// `includeIf.<condition>.path` directives under an aggregate byte budget.
pub fn load_git_config_file_with_includes_bounded(
    config_path: &Path,
    ctx: &ConfigIncludeContext,
    max_total_bytes: u64,
    fail_on_unknown_include_if: bool,
) -> Result<Vec<ExpandedCliConfigEntry>> {
    let mut state = IncludeEvalState {
        ctx,
        active_stack: Vec::new(),
        out: Vec::new(),
        remaining_bytes: Some(max_total_bytes),
        fail_on_unknown_include_if,
    };
    evaluate_include_file_recursive_with_state(&mut state, config_path, None, 0)?;
    Ok(state.out)
}

/// Expand CLI `-c` overrides in argv order, evaluating any `include.path` and
/// `includeIf.<condition>.path` directives inline with depth, cycle, and size
/// limits.
pub fn expand_cli_config_overrides_with_includes(
    overrides: &CliConfigOverrides,
    ctx: &ConfigIncludeContext,
) -> Result<Vec<ExpandedCliConfigEntry>> {
    let mut out = Vec::with_capacity(overrides.len());
    let mut active_stack = Vec::new();
    for entry in overrides.entries() {
        let is_include = entry.identity.section() == "include"
            && entry.identity.subsection().is_none()
            && entry.identity.variable() == "path";
        let include_if_cond =
            if entry.identity.section() == "includeif" && entry.identity.variable() == "path" {
                entry.identity.subsection().map(str::to_string)
            } else {
                None
            };

        out.push(ExpandedCliConfigEntry {
            raw_key: entry.raw_key.clone(),
            identity: entry.identity.clone(),
            value: entry.value.clone(),
            is_valueless: entry.is_valueless,
            origin_file: None,
        });

        let should_follow = if is_include {
            true
        } else if let Some(ref cond) = include_if_cond {
            matches_include_if_condition(cond, ctx, None)?
        } else {
            false
        };
        if should_follow {
            if entry.is_valueless {
                return Err(anyhow!("fatal: missing value for '{}'", entry.raw_key));
            }
            let target = resolve_include_target_path(&entry.value, None)?;
            evaluate_include_file_recursive(&target, None, ctx, 0, &mut active_stack, &mut out)?;
        }
    }
    Ok(out)
}

fn read_branch_name_for_storage(
    storage_root: &Path,
) -> std::pin::Pin<Box<dyn Future<Output = Result<Option<String>>> + Send + '_>> {
    Box::pin(async move {
        let authority = crate::storage::manifest::detect_storage_authority(storage_root)
            .with_context(|| {
                format!(
                    "failed to detect repository storage backend at '{}'",
                    storage_root.display()
                )
            })?;
        let (backend, sqlite_db_path) = match authority {
            crate::storage::manifest::StorageAuthority::FreshEmpty => {
                // Genuinely uninitialized storage directory (e.g. pre-init or a
                // standalone Git-layout directory without a Libra database).
                return Ok(None);
            }
            crate::storage::manifest::StorageAuthority::Manifest(layout) => {
                let db_path = (layout.backend == crate::storage::StorageBackendKind::Sqlite)
                    .then(|| storage_root.join(DATABASE));
                (layout.backend, db_path)
            }
            crate::storage::manifest::StorageAuthority::LegacySqlite { git_db_path } => (
                crate::storage::StorageBackendKind::Sqlite,
                Some(git_db_path),
            ),
        };
        let head = match backend {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_git_store_read_only(storage_root)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to open redb repository store at '{}'",
                            storage_root.display()
                        )
                    })?;
                Head::current_result_with_store(store.as_ref())
                    .await
                    .with_context(|| {
                        format!(
                            "failed to read repository HEAD at '{}'",
                            storage_root.display()
                        )
                    })?
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db_path = sqlite_db_path.unwrap_or_else(|| storage_root.join(DATABASE));
                let conn = open_scoped_config_reader(&db_path, DatabaseRole::Repository)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to open sqlite repository database '{}'",
                            db_path.display()
                        )
                    })?;
                let scope = crate::internal::worktree_scope::WorktreeScope::current();
                Head::current_for_scope_result_with_conn(&conn, &scope)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to read repository HEAD from '{}'",
                            db_path.display()
                        )
                    })?
            }
        };
        match head {
            Head::Branch(name) => Ok(Some(name)),
            Head::Detached(_) => Ok(None),
        }
    })
}

async fn resolve_include_context(local_target: LocalIdentityTarget<'_>) -> ConfigIncludeContext {
    match local_target {
        LocalIdentityTarget::CurrentRepo => match current_repo_storage_dir() {
            Ok(storage) => match read_branch_name_for_storage(&storage).await {
                Ok(branch) => ConfigIncludeContext {
                    branch,
                    branch_error: None,
                    git_dir: Some(storage),
                },
                Err(err) => ConfigIncludeContext {
                    branch: None,
                    branch_error: Some(format!("{err:#}")),
                    git_dir: Some(storage),
                },
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                ConfigIncludeContext::default()
            }
            Err(err) => ConfigIncludeContext {
                branch: None,
                branch_error: Some(format!(
                    "failed to resolve current repository storage: {err}"
                )),
                git_dir: None,
            },
        },
        LocalIdentityTarget::ExplicitDb(db_path) => {
            let git_dir = db_path.parent().map(Path::to_path_buf);
            let (branch, branch_error) = match git_dir.as_deref() {
                Some(storage) => match read_branch_name_for_storage(storage).await {
                    Ok(branch) => (branch, None),
                    Err(err) => (None, Some(format!("{err:#}"))),
                },
                None => (None, None),
            };
            ConfigIncludeContext {
                branch,
                branch_error,
                git_dir,
            }
        }
        LocalIdentityTarget::None => ConfigIncludeContext::default(),
    }
}

/// Return all expanded active CLI `-c` overrides (including entries loaded from
/// matching `include.path` / `includeIf.*.path` directives) for `local_target`.
pub async fn current_cli_config_entries_expanded(
    local_target: LocalIdentityTarget<'_>,
) -> Result<Vec<ExpandedCliConfigEntry>> {
    let Some(overrides) = current_cli_config_overrides() else {
        return Ok(Vec::new());
    };
    if overrides.is_empty() {
        return Ok(Vec::new());
    }
    if !cli_overrides_contain_includes(&overrides) {
        return Ok(overrides
            .entries()
            .iter()
            .map(|entry| ExpandedCliConfigEntry {
                raw_key: entry.raw_key.clone(),
                identity: entry.identity.clone(),
                value: entry.value.clone(),
                is_valueless: entry.is_valueless,
                origin_file: None,
            })
            .collect());
    }
    let ctx = resolve_include_context(local_target).await;
    expand_cli_config_overrides_with_includes(&overrides, &ctx)
}

async fn current_cli_config_override_last_expanded(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<ExpandedCliConfigEntry>> {
    let Some(overrides) = current_cli_config_overrides() else {
        return Ok(None);
    };
    if overrides.is_empty() {
        return Ok(None);
    }
    if !cli_overrides_contain_includes(&overrides) {
        return Ok(overrides.get_last(key).map(|entry| ExpandedCliConfigEntry {
            raw_key: entry.raw_key.clone(),
            identity: entry.identity.clone(),
            value: entry.value.clone(),
            is_valueless: entry.is_valueless,
            origin_file: None,
        }));
    }
    let expanded = current_cli_config_entries_expanded(local_target).await?;
    Ok(expanded
        .into_iter()
        .rev()
        .find(|entry| entry.identity.matches_key(key)))
}

async fn current_cli_config_override_all_expanded(
    local_target: LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Vec<ExpandedCliConfigEntry>> {
    let expanded = current_cli_config_entries_expanded(local_target).await?;
    Ok(expanded
        .into_iter()
        .filter(|entry| entry.identity.matches_key(key))
        .collect())
}

/// Validate any CLI `-c include.path` / `includeIf.*.path` directives against
/// `storage_root` (evaluating `onbranch:` against the repository's current
/// branch on re-init across both SQLite and Redb) BEFORE any `init` write.
pub async fn validate_cli_config_includes_for_storage(
    storage_root: &Path,
    is_existing_repo: bool,
) -> Result<()> {
    let Some(overrides) = current_cli_config_overrides() else {
        return Ok(());
    };
    if !cli_overrides_contain_includes(&overrides) {
        return Ok(());
    }
    let (branch, branch_error) = if is_existing_repo {
        match read_branch_name_for_storage(storage_root).await {
            Ok(branch) => (branch, None),
            Err(err) => (None, Some(format!("{err:#}"))),
        }
    } else {
        (None, None)
    };
    let ctx = ConfigIncludeContext {
        branch,
        branch_error,
        git_dir: Some(storage_root.to_path_buf()),
    };
    let _ = expand_cli_config_overrides_with_includes(&overrides, &ctx)?;
    Ok(())
}

/// Read all `(key, value)` pairs whose key starts with `prefix` across
/// `system -> global -> local -> cli (+ includes)` in Git evaluation order.
///
/// Preserves subsection case, handles SQLite and Redb identically, skips
/// future-schema global DBs and unreadable system DBs consistently with
/// [`read_cascaded_config_entries_strict`], and returns decrypted values.
pub async fn read_cascaded_config_entries_by_prefix_strict(
    local_target: LocalIdentityTarget<'_>,
    prefix: &str,
) -> Result<Vec<(String, String)>> {
    read_cascaded_config_entries_by_prefix_inner(local_target, prefix, false).await
}

/// Like [`read_cascaded_config_entries_by_prefix_strict`], except an
/// unreadable outer global config store is skipped while local repository
/// config and `-c` overrides/includes remain fail-closed.
pub async fn read_cascaded_config_entries_by_prefix_tolerant_outer(
    local_target: LocalIdentityTarget<'_>,
    prefix: &str,
) -> Result<Vec<(String, String)>> {
    read_cascaded_config_entries_by_prefix_inner(local_target, prefix, true).await
}

async fn read_cascaded_config_entries_by_prefix_inner(
    local_target: LocalIdentityTarget<'_>,
    prefix: &str,
    skip_unreadable_outer: bool,
) -> Result<Vec<(String, String)>> {
    let mut result = Vec::new();

    if let Some(path) = system_config_path() {
        match read_config_entries_by_prefix_from_db_path(&path, prefix, DatabaseRole::SystemConfig)
            .await
        {
            Ok(entries) => {
                for entry in entries {
                    let key = entry.key.clone();
                    match decrypt_strict_config_entry(entry, StrictConfigScope::System).await {
                        Ok(value) => result.push((key, value)),
                        Err(error) => {
                            tracing::debug!(
                                key = %key,
                                path = %path.display(),
                                error = %format!("{error:#}"),
                                "skipping unsupported system config prefix entry"
                            );
                        }
                    }
                }
            }
            Err(error) => {
                tracing::debug!(
                    prefix,
                    path = %path.display(),
                    error = %format!("{error:#}"),
                    "skipping unreadable system config prefix scope"
                );
            }
        }
    }

    if let Some(path) = global_config_path_for_read().await {
        match read_config_entries_by_prefix_from_db_path(&path, prefix, DatabaseRole::GlobalConfig)
            .await
        {
            Ok(entries) => {
                for entry in entries {
                    let key = entry.key.clone();
                    let value =
                        decrypt_strict_config_entry(entry, StrictConfigScope::Global).await?;
                    result.push((key, value));
                }
            }
            Err(error) if skip_unreadable_outer => {
                tracing::debug!(
                    prefix,
                    path = %path.display(),
                    error = %format!("{error:#}"),
                    "skipping unreadable outer global config prefix scope"
                );
            }
            Err(error) => skip_global_scope_if_schema_future(&path, error).await?,
        }
    }

    let local_path = match local_target {
        LocalIdentityTarget::CurrentRepo => match current_repo_storage_dir() {
            Ok(storage) => Some(storage.join(DATABASE)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).context("failed to resolve current repository storage");
            }
        },
        LocalIdentityTarget::ExplicitDb(path) => Some(path.to_path_buf()),
        LocalIdentityTarget::None => None,
    };
    if let Some(path) = local_path {
        let entries =
            read_config_entries_by_prefix_from_db_path(&path, prefix, DatabaseRole::Repository)
                .await?;
        for entry in entries {
            let key = entry.key.clone();
            let value =
                decrypt_strict_config_entry(entry, StrictConfigScope::Local(local_target)).await?;
            result.push((key, value));
        }
    }

    for entry in current_cli_config_entries_expanded(local_target).await? {
        if config_key_has_prefix(&entry.raw_key, prefix) {
            let val = if entry.is_valueless {
                VALUELESS_CONFIG_SENTINEL.to_string()
            } else {
                entry.value
            };
            result.push((entry.raw_key, val));
        }
    }

    Ok(result)
}

async fn read_config_entries_by_prefix_from_db_path(
    db_path: &Path,
    prefix: &str,
    role: DatabaseRole,
) -> Result<Vec<ConfigKvEntry>> {
    if let Some(entries) = read_git_config_env_entries_for_db_path(db_path, role).await? {
        return Ok(entries
            .into_iter()
            .filter(|entry| config_key_has_prefix(&entry.key, prefix))
            .collect());
    }
    match detect_config_backend_for_db_path(db_path, role) {
        crate::storage::StorageBackendKind::Redb => {
            let Some(store) = open_redb_config_store_for_db_path(db_path, role).await? else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            let mut seen_keys = std::collections::HashSet::new();
            for row in ConfigKv::list_all_with_store(store.as_ref())
                .await
                .with_context(|| {
                    format!("failed to query config entries in '{}'", db_path.display())
                })?
            {
                if config_key_has_prefix(&row.key, prefix) {
                    seen_keys.insert(row.key.to_ascii_lowercase());
                    out.push(row);
                }
            }
            for row in store.list_legacy_entries().await.with_context(|| {
                format!(
                    "failed to query legacy config entries in '{}'",
                    db_path.display()
                )
            })? {
                let full_key = match row.name.as_deref() {
                    Some(name) => format!("{}.{}.{}", row.configuration, name, row.key),
                    None => format!("{}.{}", row.configuration, row.key),
                };
                if config_key_has_prefix(&full_key, prefix)
                    && !seen_keys.contains(&full_key.to_ascii_lowercase())
                {
                    out.push(ConfigKvEntry {
                        key: full_key,
                        value: row.value,
                        encrypted: false,
                    });
                }
            }
            Ok(out)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            if !db_path.try_exists().with_context(|| {
                format!("failed to inspect config database '{}'", db_path.display())
            })? {
                return Ok(Vec::new());
            }
            let conn = open_scoped_config_reader(db_path, role)
                .await
                .with_context(|| {
                    format!("failed to open config database '{}'", db_path.display())
                })?;
            let mut out = Vec::new();
            let mut seen_keys = std::collections::HashSet::new();
            if scoped_config_has_kv(&conn, role).await? {
                let rows = config_kv::Entity::find()
                    .order_by_asc(config_kv::Column::Id)
                    .all(&conn)
                    .await
                    .with_context(|| {
                        format!("failed to query config entries in '{}'", db_path.display())
                    })?;
                for row in &rows {
                    if config_key_has_prefix(&row.key, prefix) {
                        seen_keys.insert(row.key.to_ascii_lowercase());
                        out.push(ConfigKvEntry::from_model(row));
                    }
                }
            }
            if crate::internal::db::sqlite_schema_contains(&conn, "table", "config")
                .await
                .with_context(|| {
                    format!(
                        "failed to inspect legacy config schema in '{}'",
                        db_path.display()
                    )
                })?
            {
                let legacy_rows = config::Entity::find()
                    .order_by_asc(config::Column::Id)
                    .all(&conn)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to query legacy config entries in '{}'",
                            db_path.display()
                        )
                    })?;
                for row in &legacy_rows {
                    let full_key = match row.name.as_deref() {
                        Some(name) => format!("{}.{}.{}", row.configuration, name, row.key),
                        None => format!("{}.{}", row.configuration, row.key),
                    };
                    if config_key_has_prefix(&full_key, prefix)
                        && !seen_keys.contains(&full_key.to_ascii_lowercase())
                    {
                        out.push(ConfigKvEntry {
                            key: full_key,
                            value: row.value.clone(),
                            encrypted: false,
                        });
                    }
                }
            }
            Ok(out)
        }
    }
}

/// Read an `alias.<name>` entry from a single Git-layout INI config file
/// (read-only, bounded size, following nested `include`/`includeIf` safely).
fn lookup_alias_in_git_ini_file(
    config_path: &Path,
    alias_name: &str,
    ctx: &ConfigIncludeContext,
) -> Result<Option<String>> {
    let Some((_, _)) = read_bounded_ini_file(config_path)? else {
        return Ok(None);
    };
    let mut expanded = Vec::new();
    let mut stack = Vec::new();
    evaluate_include_file_recursive(config_path, None, ctx, 0, &mut stack, &mut expanded)?;
    let target_key = format!("alias.{alias_name}");
    Ok(expanded
        .into_iter()
        .rev()
        .find(|entry| entry.identity.matches_key(&target_key) && !entry.is_valueless)
        .map(|entry| entry.value))
}

/// Locate candidate read-only Git-layout repository `config` files for `[alias]`
/// fallback (`GIC-15` / `TC-1697` / `t0001#5`), without mutating any DB.
fn candidate_git_layout_repo_config_files() -> Vec<(PathBuf, ConfigIncludeContext)> {
    let mut candidates = Vec::new();
    if let Ok(storage_root) = try_get_storage_path(None) {
        let ctx = ConfigIncludeContext {
            branch: None,
            branch_error: None,
            git_dir: Some(storage_root.clone()),
        };
        candidates.push((storage_root.join("config"), ctx.clone()));
        if storage_root
            .file_name()
            .is_some_and(|name| name == ROOT_DIR)
            && let Some(worktree) = storage_root.parent()
        {
            candidates.push((worktree.join(".git").join("config"), ctx));
        }
    } else if let Ok(cwd) = std::env::current_dir() {
        // Walk upward boundedly for a standalone `.git/config` or bare Git repo
        // (`HEAD` + `objects` + `config`) when outside a Libra repository.
        let mut dir = cwd.as_path();
        for _ in 0..64 {
            let dot_git_cfg = dir.join(".git").join("config");
            if dot_git_cfg.is_file() {
                candidates.push((
                    dot_git_cfg,
                    ConfigIncludeContext {
                        branch: None,
                        branch_error: None,
                        git_dir: Some(dir.join(".git")),
                    },
                ));
                break;
            }
            let bare_cfg = dir.join("config");
            if bare_cfg.is_file() && dir.join("HEAD").is_file() && dir.join("objects").is_dir() {
                candidates.push((
                    bare_cfg,
                    ConfigIncludeContext {
                        branch: None,
                        branch_error: None,
                        git_dir: Some(dir.to_path_buf()),
                    },
                ));
                break;
            }
            let Some(parent) = dir.parent() else {
                break;
            };
            dir = parent;
        }
    }
    candidates
}

fn candidate_git_layout_global_config_files() -> Vec<PathBuf> {
    if let Some(override_global) = git_config_global_env_override() {
        return match override_global {
            GitConfigEnvOverride::Disabled => Vec::new(),
            GitConfigEnvOverride::File(path) => vec![path],
        };
    }
    #[cfg(windows)]
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()));
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty());
    let mut files = Vec::new();
    if let Some(home) = home.as_deref() {
        files.push(PathBuf::from(home).join(".gitconfig"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        files.push(PathBuf::from(xdg).join("git").join("config"));
    } else if let Some(home) = home.as_deref() {
        files.push(
            PathBuf::from(home)
                .join(".config")
                .join("git")
                .join("config"),
        );
    }
    files
}

/// Resolve `alias.<name>` with full Git compatibility precedence (`GIC-15`):
///
/// 1. CLI `-c` overrides (and `-c` includes)
/// 2. Libra local repository DB (SQLite or Redb)
/// 3. Read-only Git-layout repository `config` file (`<storage_root>/config` /
///    `.git/config`, never mutating the Libra DB — `TC-1697` / `t0001#5`)
/// 4. Libra global config DB
/// 5. Read-only Git global config files (`~/.gitconfig`, `$XDG_CONFIG_HOME/git/config`)
/// 6. Libra system config DB
pub async fn resolve_alias_value_with_git_fallback(alias_name: &str) -> Result<Option<String>> {
    let key = format!("alias.{alias_name}");

    // 1. CLI `-c` overrides (+ includes).
    if let Some(entry) =
        current_cli_config_override_last_expanded(LocalIdentityTarget::CurrentRepo, &key).await?
    {
        return Ok(Some(entry.value));
    }

    // 2. Libra local repository DB.
    if let Some(entry) =
        local_config_entry_for_target_case_insensitive(LocalIdentityTarget::CurrentRepo, &key)
            .await?
    {
        return Ok(Some(
            decrypt_strict_config_entry(
                entry,
                StrictConfigScope::Local(LocalIdentityTarget::CurrentRepo),
            )
            .await?,
        ));
    }

    // 3. Read-only Git-layout repository `config` file fallback.
    for (cfg_path, mut ctx) in candidate_git_layout_repo_config_files() {
        if let Some(ref storage) = ctx.git_dir {
            match read_branch_name_for_storage(storage).await {
                Ok(branch) => ctx.branch = branch,
                Err(err) => ctx.branch_error = Some(format!("{err:#}")),
            }
        }
        if let Some(value) = lookup_alias_in_git_ini_file(&cfg_path, alias_name, &ctx)? {
            return Ok(Some(value));
        }
    }

    // 4. Libra global config DB.
    if let Some(path) = global_config_path_for_read().await {
        match read_config_entry_from_db_path_case_insensitive(
            &path,
            &key,
            DatabaseRole::GlobalConfig,
        )
        .await
        {
            Ok(Some(entry)) => {
                return Ok(Some(
                    decrypt_strict_config_entry(entry, StrictConfigScope::Global).await?,
                ));
            }
            Ok(None) => {}
            Err(error) => skip_global_scope_if_schema_future(&path, error).await?,
        }
    }

    // 5. Read-only Git global INI fallback (`~/.gitconfig`, XDG git config).
    let global_ctx = resolve_include_context(LocalIdentityTarget::CurrentRepo).await;
    for cfg_path in candidate_git_layout_global_config_files() {
        if let Ok(Some(value)) = lookup_alias_in_git_ini_file(&cfg_path, alias_name, &global_ctx) {
            return Ok(Some(value));
        }
    }

    // 6. Libra system config DB.
    if let Some(path) = system_config_path()
        && let Ok(Some(entry)) =
            read_config_entry_from_db_path_case_insensitive(&path, &key, DatabaseRole::SystemConfig)
                .await
        && let Ok(value) = decrypt_strict_config_entry(entry, StrictConfigScope::System).await
    {
        return Ok(Some(value));
    }

    Ok(None)
}

/// Prepared Git-compatible `!<shell>` alias execution context (`GIC-15` / `DEFER-GII-01`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellAliasInvocation {
    /// Alias body with the leading `'!'` stripped.
    pub shell_body: String,
    /// Non-bare worktree root to `chdir` into before executing the shell alias
    /// (matching Git's `run_command` toplevel execution contract), or `None`
    /// when outside a worktree or in a bare repository.
    pub worktree_root: Option<PathBuf>,
    /// Value for `GIT_PREFIX`: relative path from `worktree_root` to the
    /// caller's original cwd with `/` separators and trailing `/` when
    /// non-empty, or `""` at the worktree root / outside a worktree.
    pub git_prefix: String,
    /// Positional arguments forwarded to the shell alias (`"$@"`).
    pub extra_args: Vec<std::ffi::OsString>,
}

/// Compute the Git-compatible execution context (`worktree_root` and
/// `GIT_PREFIX`) for a `!`-prefixed shell alias (`GIC-15`).
pub fn prepare_shell_alias_invocation(
    raw_alias_value: &str,
    extra_args: Vec<std::ffi::OsString>,
) -> ShellAliasInvocation {
    let shell_body = raw_alias_value
        .strip_prefix('!')
        .unwrap_or(raw_alias_value)
        .to_string();
    let cwd = std::env::current_dir().ok();
    let worktree_root = if crate::utils::util::global_bare_context_active() {
        None
    } else {
        crate::utils::util::try_working_dir().ok()
    };
    let git_prefix = match (worktree_root.as_deref(), cwd.as_deref()) {
        (Some(root), Some(cur)) => compute_git_prefix(root, cur),
        _ => String::new(),
    };
    ShellAliasInvocation {
        shell_body,
        worktree_root,
        git_prefix,
        extra_args,
    }
}

/// Pure helper computing Git's `GIT_PREFIX` env var from `worktree_root` and `cwd`.
pub fn compute_git_prefix(worktree_root: &Path, cwd: &Path) -> String {
    let rel_owned: Option<PathBuf> = match cwd.strip_prefix(worktree_root) {
        Ok(r) => Some(r.to_path_buf()),
        Err(_) => std::fs::canonicalize(worktree_root)
            .ok()
            .zip(std::fs::canonicalize(cwd).ok())
            .and_then(|(root, cur)| cur.strip_prefix(&root).ok().map(Path::to_path_buf)),
    };
    let Some(rel_path) = rel_owned else {
        return String::new();
    };
    let normalized = normalize_slashes(&rel_path);
    let trimmed = normalized.trim_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("{trimmed}/")
    }
}

/// Escape a single forwarded argument for safe appending to a Windows
/// `cmd.exe /C` command line. Kept as a public re-export for shell-alias
/// callers and tests that imported it from this module.
pub use crate::utils::shell_cmd::escape_windows_cmd_arg;

/// Build the Windows `cmd.exe /C` command string for a shell alias by escaping
/// every forwarded argument for `cmd.exe` and MSVCRT argv parsing.
///
/// Compiled unconditionally on all platforms so Windows command-injection
/// defenses are tested on every target.
pub fn format_windows_shell_alias_command(
    shell_body: &str,
    extra_args: &[std::ffi::OsString],
) -> Result<String> {
    crate::utils::shell_cmd::format_windows_shell_command(shell_body, extra_args)
}

/// Build the `std::process::Command` for executing a [`ShellAliasInvocation`]
/// using `/bin/sh -c '<body_without_bang> "$@"' sh <extra_args...>` on Unix
/// (or `cmd.exe /V:OFF /S /C` on Windows), setting `GIT_PREFIX` and worktree
/// cwd cleanly.
pub fn build_shell_alias_command(inv: &ShellAliasInvocation) -> Result<std::process::Command> {
    let mut cmd = crate::utils::shell_cmd::build_shell_command(&inv.shell_body, &inv.extra_args)?;
    if let Some(root) = &inv.worktree_root {
        cmd.current_dir(root);
    }
    cmd.env("GIT_PREFIX", &inv.git_prefix);
    Ok(cmd)
}

// ─────────────────────────────────────────────────────────────────────────────
// Sensitive key detection
// ─────────────────────────────────────────────────────────────────────────────

/// Returns `true` if the key holds sensitive material that should be
/// encrypted and redacted by default.
///
/// Detection rules (applied case-insensitively):
/// 1. `vault.env.*` — every entry under the env vault namespace.
/// 2. Anything ending in `.privkey` — SSH/PGP private keys.
/// 3. Hardcoded vault internals (`vault.unsealkey`, `vault.roottoken`).
/// 4. Substring match on the *last* dotted segment (after stripping `_`/`-`):
///    `secret`, `token`, `password`, `credential`, `privatekey`, `accesskey`,
///    `apikey`, `secretkey`.
/// 5. Explicit exemption: keys ending in `pubkey` / `publickey` are treated
///    as non-sensitive even though they contain `key`.
pub fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();

    // Exact-match vault internals
    if lower.starts_with("vault.env.") {
        return true;
    }
    // Host-token records (lore.md 1.6): owned exclusively by `libra auth` —
    // config get/set/list/unset must neither dump nor forge nor delete them.
    if lower.starts_with("auth.token.") {
        return true;
    }
    if lower.ends_with(".privkey") {
        return true;
    }
    if lower == "vault.unsealkey" || lower == "vault.roottoken" || lower == "vault.roottoken_enc" {
        return true;
    }

    // Normalize the last segment: remove `_` and `-`, lowercase
    let last_segment = lower.rsplit('.').next().unwrap_or(&lower);
    let normalized: String = last_segment
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .collect();

    // Explicit exclusion for public keys
    if normalized.ends_with("pubkey") || normalized.ends_with("publickey") {
        return false;
    }

    // Check for sensitive substrings in the normalized last segment
    const SENSITIVE_SUBSTRINGS: &[&str] = &[
        "secret",
        "token",
        "password",
        "credential",
        "privatekey",
        "accesskey",
        "apikey",
        "secretkey",
    ];
    SENSITIVE_SUBSTRINGS.iter().any(|s| normalized.contains(s))
}

/// Returns `true` if the key is a vault internal credential that cannot
/// be `--reveal`ed or stored with `--plaintext`.
///
/// Vault internals (unseal key, root token, repo private key) must remain
/// encrypted at all times. The CLI consults this predicate before honouring
/// `--reveal` or `--plaintext` flags.
pub fn is_vault_internal_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.ends_with(".privkey")
        || lower == "vault.unsealkey"
        || lower == "vault.roottoken"
        || lower == "vault.roottoken_enc"
        // Imported GPG secret key (plan-20260921 ADR-VG-02): must be redacted
        // on every read path and can never be revealed.
        || lower == "vault.gpg.seckey_enc"
        // `libra auth` token records: unset via config would be an unaudited
        // logout outside the owner API.
        || lower.starts_with("auth.token.")
}

// ─────────────────────────────────────────────────────────────────────────────
// Legacy Config API (deprecated)
// ─────────────────────────────────────────────────────────────────────────────
//
// The methods below are retained for backwards compatibility with the original
// three-column `config` table. New code should use [`ConfigKv`] instead, which
// supports encryption and richer multi-value semantics.
//
// Many of these legacy helpers `unwrap()` on storage errors. That's deliberate
// for the deprecation period: once a migration is complete the table will be
// dropped, and surfacing failures loudly is preferable to silent fallback.

/// Marker type for the deprecated three-column config API. Use [`ConfigKv`].
#[deprecated(note = "use ConfigKv instead")]
pub struct Config;

/// Internal helper: lets us treat both `DatabaseConnection` and
/// `&DatabaseConnection` uniformly when wiring legacy `Config::*` methods.
/// Avoids extra clones inside the deprecated layer.
trait DatabaseConnectionRef {
    fn as_db_conn_ref(&self) -> &DatabaseConnection;
}

impl DatabaseConnectionRef for DatabaseConnection {
    fn as_db_conn_ref(&self) -> &DatabaseConnection {
        self
    }
}

impl DatabaseConnectionRef for &DatabaseConnection {
    fn as_db_conn_ref(&self) -> &DatabaseConnection {
        self
    }
}

/// Resolved view of a `remote.<name>.*` section.
///
/// Carries only the bare minimum needed by `push`/`fetch`/`clone` flows; the
/// raw URL is whatever the user typed (no scheme normalisation).
#[derive(Clone, Debug)]
pub struct RemoteConfig {
    /// Remote alias, e.g. `origin`.
    pub name: String,
    /// Fetch URL exactly as configured.
    pub url: String,
}
/// Resolved view of `branch.<name>.{remote,merge}` for upstream tracking.
///
/// `merge` is normalised to a short branch name (no `refs/heads/` prefix).
#[allow(dead_code)]
pub struct BranchConfig {
    /// Local branch name.
    pub name: String,
    /// Upstream branch name (e.g. `main`), already stripped of `refs/heads/`.
    pub merge: String,
    /// Upstream remote alias (e.g. `origin`).
    pub remote: String,
}

/*
 * =================================================================================
 * NOTE: Transaction Safety Pattern (`_with_conn`)
 * =================================================================================
 *
 * This module follows the `_with_conn` pattern for transaction safety.
 *
 * - Public functions (e.g., `get`, `update`) acquire a new database
 *   connection from the pool and are suitable for single, non-transactional operations.
 *
 * - `*_with_conn` variants (e.g., `get_with_conn`, `update_with_conn`)
 *   accept an existing connection or transaction handle (`&C where C: ConnectionTrait`).
 *
 * **WARNING**: To use these functions within a database transaction (e.g., inside
 * a `db.transaction(|txn| { ... })` block), you MUST call the `*_with_conn`
 * variant, passing the transaction handle `txn`. Calling a public version from
 * inside a transaction will try to acquire a second connection from the pool,
 * leading to a deadlock.
 *
 * Correct Usage (in a transaction): `Config::update_with_conn(txn, ...).await;`
 * Incorrect Usage (in a transaction): `Config::update(...).await;` // DEADLOCK!
 */
#[allow(deprecated)]
impl Config {
    /// Insert a row into the legacy `config` table without checking for
    /// existing entries. Panics on storage errors — this is the deprecated
    /// path; new code should call [`ConfigKv::add`] / [`ConfigKv::set`].
    pub async fn insert_with_conn<C: ConnectionTrait>(
        db: &C,
        configuration: &str,
        name: Option<&str>,
        key: &str,
        value: &str,
    ) {
        let config = ActiveModel {
            configuration: Set(configuration.to_owned()),
            name: Set(name.map(|s| s.to_owned())),
            key: Set(key.to_owned()),
            value: Set(value.to_owned()),
            ..Default::default()
        };
        // INVARIANT (deprecated lossy API): storage failures here are
        // unrecoverable for this legacy path. ConfigKv::add / ConfigKv::set
        // surface the same failure as a typed error.
        config
            .save(db)
            .await
            .expect("legacy Config::insert_with_conn: DB save failed");
    }

    /// Update an existing config row's value. Panics if no matching row
    /// exists. Deprecated; prefer [`ConfigKv::set`].
    pub async fn update_with_conn<C: ConnectionTrait>(
        db: &C,
        configuration: &str,
        name: Option<&str>,
        key: &str,
        value: &str,
    ) -> Model {
        // INVARIANT (deprecated lossy API): callers must have verified the
        // (configuration, name, key) tuple exists before calling. The
        // SeaORM `find().one()` returns `Result<Option<Model>, DbErr>`, so
        // the outer .expect() surfaces query failures and the inner
        // .expect() surfaces the missing-row case. Both are unrecoverable
        // for this legacy path; ConfigKv::set replaces the whole sequence
        // with an upsert and explicit errors.
        let mut config: ActiveModel = config::Entity::find()
            .filter(config::Column::Configuration.eq(configuration))
            .filter(match name {
                Some(str) => config::Column::Name.eq(str),
                None => config::Column::Name.is_null(),
            })
            .filter(config::Column::Key.eq(key))
            .one(db)
            .await
            .expect("legacy Config::update_with_conn: DB query failed")
            .expect("legacy Config::update_with_conn: target config row missing (use ConfigKv::set for upsert semantics)")
            .into();
        config.value = Set(value.to_owned());
        config
            .update(db)
            .await
            .expect("legacy Config::update_with_conn: DB update failed")
    }

    /// Internal: list every legacy row matching `(configuration, name, key)`.
    /// Used by `get*`/`get_all*` and the delete pipeline.
    async fn query_with_conn<C: ConnectionTrait>(
        db: &C,
        configuration: &str,
        name: Option<&str>,
        key: &str,
    ) -> Vec<Model> {
        config::Entity::find()
            .filter(config::Column::Configuration.eq(configuration))
            .filter(match name {
                Some(str) => config::Column::Name.eq(str),
                None => config::Column::Name.is_null(),
            })
            .filter(config::Column::Key.eq(key))
            .all(db)
            .await
            .expect("legacy Config::query_with_conn: DB query failed")
    }

    /// Get the first matching value (insertion order). Returns `None` for
    /// missing keys. Deprecated; prefer [`ConfigKv::get`].
    pub async fn get_with_conn<C: ConnectionTrait>(
        db: &C,
        configuration: &str,
        name: Option<&str>,
        key: &str,
    ) -> Option<String> {
        let values = Self::query_with_conn(db, configuration, name, key).await;
        values.first().map(|c| c.value.to_owned())
    }

    /// Legacy `branch.<branch>.remote` lookup. Deprecated;
    /// prefer [`ConfigKv::get_remote_with_conn`].
    pub async fn get_remote_with_conn<C: ConnectionTrait>(db: &C, branch: &str) -> Option<String> {
        Config::get_with_conn(db, "branch", Some(branch), "remote").await
    }

    /// Legacy upstream-remote lookup. Returns `Err(())` (note: unit error,
    /// not anyhow) when HEAD is detached. Deprecated; prefer
    /// [`ConfigKv::get_current_remote_with_conn`].
    pub async fn get_current_remote_with_conn<C: ConnectionTrait>(
        db: &C,
    ) -> Result<Option<String>> {
        match Head::current_with_conn(db).await {
            Head::Branch(name) => Ok(Config::get_remote_with_conn(db, &name).await),
            Head::Detached(_) => {
                anyhow::bail!("HEAD is detached, cannot get remote")
            }
        }
    }

    /// Legacy fetch-URL lookup. **Panics** when the URL is missing — this
    /// pre-dates the structured error path and is preserved for compatibility
    /// only. Deprecated; prefer [`ConfigKv::get_remote_url_with_conn`].
    pub async fn get_remote_url_with_conn<C: ConnectionTrait>(db: &C, remote: &str) -> String {
        match Config::get_with_conn(db, "remote", Some(remote), "url").await {
            Some(url) => url,
            None => panic!("fatal: No URL configured for remote '{remote}'."),
        }
    }

    /// Legacy "URL of the current branch's upstream" lookup.
    pub async fn get_current_remote_url_with_conn<C: ConnectionTrait>(db: &C) -> Option<String> {
        // INVARIANT (deprecated lossy API): `get_current_remote_with_conn`
        // returns Err(()) only when HEAD is detached, after already
        // printing a `fatal: HEAD is detached, cannot get remote` message
        // to stderr. The legacy contract is to panic in that case rather
        // than silently treat it as "no remote"; callers that need
        // graceful handling should use `ConfigKv::get_current_remote_url_with_conn`.
        match Config::get_current_remote_with_conn(db)
            .await
            .expect("legacy Config::get_current_remote_url_with_conn: HEAD is detached")
        {
            Some(remote) => Some(Config::get_remote_url_with_conn(db, &remote).await),
            None => None,
        }
    }

    /// Legacy multi-value getter. Returns every `value` for the matching
    /// triple in insertion order. Deprecated.
    pub async fn get_all_with_conn<C: ConnectionTrait>(
        db: &C,
        configuration: &str,
        name: Option<&str>,
        key: &str,
    ) -> Vec<String> {
        Self::query_with_conn(db, configuration, name, key)
            .await
            .iter()
            .map(|c| c.value.to_owned())
            .collect()
    }

    /// Legacy `git config --list` equivalent: emits `(dotted_key, value)`
    /// pairs for every row in the table. Deprecated.
    pub async fn list_all_with_conn<C: ConnectionTrait>(db: &C) -> Vec<(String, String)> {
        config::Entity::find()
            .all(db)
            .await
            .expect("legacy Config::list_all_with_conn: DB query failed")
            .iter()
            .map(|m| {
                (
                    match &m.name {
                        Some(n) => m.configuration.to_owned() + "." + n + "." + &m.key,
                        None => m.configuration.to_owned() + "." + &m.key,
                    },
                    m.value.to_owned(),
                )
            })
            .collect()
    }

    /// Delete one or all matching legacy config rows.
    ///
    /// Boundary conditions:
    /// - `valuepattern` filters by substring match against the row's value.
    /// - `delete_all = false` stops after the first deletion (mirrors
    ///   `git config --unset`).
    /// - Returns the underlying `DbErr` on failure; rows already deleted
    ///   before the failure remain deleted (no implicit transaction).
    pub async fn remove_config_with_conn<C: ConnectionTrait>(
        db: &C,
        configuration: &str,
        name: Option<&str>,
        key: &str,
        valuepattern: Option<&str>,
        delete_all: bool,
    ) -> Result<(), sea_orm::DbErr> {
        let entries: Vec<Model> = Self::query_with_conn(db, configuration, name, key).await;
        for e in entries {
            match valuepattern {
                Some(vp) => {
                    if e.value.contains(vp) {
                        e.delete(db).await?;
                    } else {
                        continue;
                    }
                }
                None => {
                    e.delete(db).await?;
                }
            };
            if !delete_all {
                break;
            }
        }
        Ok(())
    }

    /// Legacy "remove every `remote.<name>.*` row" helper. Returns
    /// `Err(String)` (note: not anyhow) when the remote does not exist.
    pub async fn remove_remote_with_conn<C: ConnectionTrait>(
        db: &C,
        name: &str,
    ) -> Result<(), String> {
        let remote = config::Entity::find()
            .filter(config::Column::Configuration.eq("remote"))
            .filter(config::Column::Name.eq(name))
            .all(db)
            .await
            .expect("legacy Config::remove_remote_with_conn: DB query failed");
        if remote.is_empty() {
            return Err(format!("fatal: No such remote: {name}"));
        }
        for r in remote {
            let r: ActiveModel = r.into();
            r.delete(db)
                .await
                .expect("legacy Config::remove_remote_with_conn: DB delete failed");
        }
        Ok(())
    }

    fn legacy_dotted_key(configuration: &str, name: Option<&str>, key: &str) -> String {
        match name {
            Some(n) => format!("{configuration}.{n}.{key}"),
            None => format!("{configuration}.{key}"),
        }
    }

    fn detect_current_backend() -> crate::storage::StorageBackendKind {
        crate::storage::runtime::detect_current_repo_backend()
            .unwrap_or(crate::storage::StorageBackendKind::Sqlite)
    }

    /// Pool-acquiring counterpart of [`Self::insert_with_conn`]. Deprecated.
    pub async fn insert(configuration: &str, name: Option<&str>, key: &str, value: &str) {
        match Self::detect_current_backend() {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                    .await
                    .expect("legacy Config::insert: failed to open redb config store");
                let dotted = Self::legacy_dotted_key(configuration, name, key);
                store
                    .add(&dotted, value, false)
                    .await
                    .expect("legacy Config::insert: redb store add failed");
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::insert_with_conn(&db, configuration, name, key, value).await;
            }
        }
    }

    /// Update one configuration entry in database using given configuration, name, key and value.
    pub async fn update(configuration: &str, name: Option<&str>, key: &str, value: &str) -> Model {
        match Self::detect_current_backend() {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                    .await
                    .expect("legacy Config::update: failed to open redb config store");
                let dotted = Self::legacy_dotted_key(configuration, name, key);
                store
                    .set(&dotted, value, false)
                    .await
                    .expect("legacy Config::update: redb store set failed");
                Model {
                    id: 0,
                    configuration: configuration.to_string(),
                    name: name.map(str::to_string),
                    key: key.to_string(),
                    value: value.to_string(),
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::update_with_conn(&db, configuration, name, key, value).await
            }
        }
    }

    /// Get one configuration value (legacy table). Deprecated.
    pub async fn get(configuration: &str, name: Option<&str>, key: &str) -> Option<String> {
        match Self::detect_current_backend() {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_only()
                    .await
                    .expect("legacy Config::get: failed to open redb config store");
                let dotted = Self::legacy_dotted_key(configuration, name, key);
                store
                    .get_all(&dotted)
                    .await
                    .expect("legacy Config::get: redb store query failed")
                    .into_iter()
                    .next()
                    .map(|e| e.value)
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::get_with_conn(&db, configuration, name, key).await
            }
        }
    }

    /// Get remote repo name by branch name (legacy).
    /// - Returns `None` when `branch.<name>.remote` is unset; callers usually
    ///   need to `branch --set-upstream` first.
    pub async fn get_remote(branch: &str) -> Option<String> {
        match Self::detect_current_backend() {
            crate::storage::StorageBackendKind::Redb => {
                Self::get("branch", Some(branch), "remote").await
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::get_remote_with_conn(&db, branch).await
            }
        }
    }

    /// Get remote repo name of current branch (legacy).
    /// Returns `Err(())` when HEAD is detached.
    pub async fn get_current_remote() -> Result<Option<String>> {
        match Self::detect_current_backend() {
            crate::storage::StorageBackendKind::Redb => match Head::current().await {
                Head::Branch(name) => Ok(Self::get_remote(&name).await),
                Head::Detached(_) => anyhow::bail!("HEAD is detached, cannot get remote"),
            },
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::get_current_remote_with_conn(&db).await
            }
        }
    }

    /// Pool-acquiring counterpart of [`Self::get_remote_url_with_conn`].
    /// Panics when no URL is configured (legacy behaviour).
    pub async fn get_remote_url(remote: &str) -> String {
        match Self::detect_current_backend() {
            crate::storage::StorageBackendKind::Redb => {
                match Self::get("remote", Some(remote), "url").await {
                    Some(url) => url,
                    None => panic!("fatal: No URL configured for remote '{remote}'."),
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::get_remote_url_with_conn(&db, remote).await
            }
        }
    }

    /// Returns `None` if no remote is set on the current branch.
    pub async fn get_current_remote_url() -> Option<String> {
        match Self::detect_current_backend() {
            crate::storage::StorageBackendKind::Redb => match Self::get_current_remote()
                .await
                .expect("legacy Config::get_current_remote_url: HEAD is detached")
            {
                Some(remote) => Some(Self::get_remote_url(&remote).await),
                None => None,
            },
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::get_current_remote_url_with_conn(&db).await
            }
        }
    }

    /// Get all configuration values (legacy multi-value reader).
    /// e.g. `remote.origin.fetch` may have multiple entries.
    pub async fn get_all(configuration: &str, name: Option<&str>, key: &str) -> Vec<String> {
        match Self::detect_current_backend() {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_only()
                    .await
                    .expect("legacy Config::get_all: failed to open redb config store");
                let dotted = Self::legacy_dotted_key(configuration, name, key);
                store
                    .get_all(&dotted)
                    .await
                    .expect("legacy Config::get_all: redb store query failed")
                    .into_iter()
                    .map(|e| e.value)
                    .collect()
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::get_all_with_conn(&db, configuration, name, key).await
            }
        }
    }

    /// Get literally all the entries in database without any filtering.
    pub async fn list_all() -> Vec<(String, String)> {
        match Self::detect_current_backend() {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_only()
                    .await
                    .expect("legacy Config::list_all: failed to open redb config store");
                store
                    .list_all()
                    .await
                    .expect("legacy Config::list_all: redb store query failed")
                    .into_iter()
                    .map(|e| (e.key, e.value))
                    .collect()
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::list_all_with_conn(&db).await
            }
        }
    }

    /// Delete one or all configuration entries using given key and value pattern.
    pub async fn remove_config(
        configuration: &str,
        name: Option<&str>,
        key: &str,
        valuepattern: Option<&str>,
        delete_all: bool,
    ) -> Result<(), sea_orm::DbErr> {
        match Self::detect_current_backend() {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                    .await
                    .map_err(|e| sea_orm::DbErr::Custom(e.to_string()))?;
                let dotted = Self::legacy_dotted_key(configuration, name, key);
                let entries = store
                    .get_all(&dotted)
                    .await
                    .map_err(|e| sea_orm::DbErr::Custom(e.to_string()))?;
                let mut kept = Vec::with_capacity(entries.len());
                let mut removed_any = false;
                for entry in entries {
                    let matches = valuepattern.is_none_or(|vp| entry.value.contains(vp));
                    if matches && (delete_all || !removed_any) {
                        removed_any = true;
                    } else {
                        kept.push(entry);
                    }
                }
                if removed_any {
                    store
                        .unset_all(&dotted)
                        .await
                        .map_err(|e| sea_orm::DbErr::Custom(e.to_string()))?;
                    for entry in kept {
                        store
                            .add(&dotted, &entry.value, entry.encrypted)
                            .await
                            .map_err(|e| sea_orm::DbErr::Custom(e.to_string()))?;
                    }
                }
                Ok(())
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::remove_config_with_conn(
                    db.as_db_conn_ref(),
                    configuration,
                    name,
                    key,
                    valuepattern,
                    delete_all,
                )
                .await
            }
        }
    }

    /// Remove every row matching the given `(configuration, name, key)` triple.
    pub async fn remove(
        configuration: &str,
        name: Option<&str>,
        key: &str,
    ) -> Result<(), sea_orm::DbErr> {
        Self::remove_config(configuration, name, key, None, true).await
    }

    // NOTE: `remove_by_section` was once contemplated as a `--remove-section`
    // implementation but never landed; new section-wide deletion goes through
    // [`ConfigKv::get_by_prefix`] + per-row delete.

    /// Pool-acquiring counterpart of [`Self::remove_remote_with_conn`].
    pub async fn remove_remote(name: &str) -> Result<(), String> {
        match Self::detect_current_backend() {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                    .await
                    .map_err(|e| e.to_string())?;
                let prefix = format!("remote.{name}.");
                let entries = store
                    .get_by_prefix(&prefix)
                    .await
                    .map_err(|e| e.to_string())?;
                if entries.is_empty() {
                    return Err(format!("fatal: No such remote: {name}"));
                }
                let mut keys: Vec<String> = entries.into_iter().map(|e| e.key).collect();
                keys.sort();
                keys.dedup();
                for k in keys {
                    store.unset_all(&k).await.map_err(|e| e.to_string())?;
                }
                Ok(())
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Self::remove_remote_with_conn(&db, name).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::Statement;

    use super::*;

    #[test]
    #[serial_test::serial(env)]
    fn expand_tilde_path_falls_back_to_userprofile_and_accepts_windows_separator() {
        use crate::utils::test::ScopedEnvVar;

        let _home = ScopedEnvVar::unset("HOME");
        let profile = std::path::PathBuf::from(r"C:\Users\Jane Doe");
        let _profile = ScopedEnvVar::set("USERPROFILE", &profile);

        assert_eq!(expand_tilde_path("~/key"), profile.join("key"));
        assert_eq!(expand_tilde_path("~\\key"), profile.join("key"));
        assert_eq!(expand_tilde_path("~"), profile);
        assert_eq!(expand_tilde_path("~user/key"), PathBuf::from("~user/key"));
    }

    mod env_restore_tests {
        include!("config/env_restore_tests.rs");
    }

    #[tokio::test]
    async fn fix_npr_config_replacement_set() {
        use crate::internal::db::{begin_write_transaction, create_database};
        let temp = tempfile::tempdir().unwrap();
        let db = create_database(temp.path().join("config.db").to_str().unwrap())
            .await
            .unwrap();
        for key in ["probe.under_score", "probe.percent%", r"probe.back\slash"] {
            let other_case = key.to_ascii_uppercase();
            let nearby = key.replace('_', "X").replace('%', "Y").replace('\\', "Z");
            ConfigKv::add_with_conn(&db, &other_case, "synthetic-encrypted", true)
                .await
                .unwrap();
            ConfigKv::add_with_conn(&db, &nearby, "nearby-bytes", false)
                .await
                .unwrap();
            let nearby_before = config_kv::Entity::find()
                .filter(config_kv::Column::Key.eq(&nearby))
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            let replacement = ConfigKv::select_set_replacement_with_conn(&db, key)
                .await
                .unwrap();
            assert!(!replacement.exact);
            assert_eq!(replacement.rows.len(), 1);
            assert_eq!(replacement.rows[0].key, other_case);
            assert!(replacement.has_encrypted());
            // The public raw-storage API retains historical flag inheritance.
            ConfigKv::set_with_conn(&db, key, "synthetic-raw-bytes", false)
                .await
                .unwrap();
            let exact = ConfigKv::select_set_replacement_with_conn(&db, key)
                .await
                .unwrap();
            assert!(exact.exact && exact.has_encrypted());
            let before = exact.rows[0].clone();
            let txn = begin_write_transaction(&db).await.unwrap();
            let error = ConfigKv::set_prepared_with_conn(&txn, key, "rejected-plaintext", false)
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "cannot replace an encrypted configuration value with plaintext"
            );
            txn.rollback().await.unwrap();
            assert_eq!(
                ConfigKv::select_set_replacement_with_conn(&db, key)
                    .await
                    .unwrap()
                    .rows[0],
                before
            );
            let txn = begin_write_transaction(&db).await.unwrap();
            ConfigKv::set_prepared_with_conn(&txn, key, "prepared-ciphertext", true)
                .await
                .unwrap();
            txn.commit().await.unwrap();
            let after = ConfigKv::select_set_replacement_with_conn(&db, key)
                .await
                .unwrap()
                .rows
                .remove(0);
            assert_eq!(after.id, before.id);
            assert_eq!(after.encrypted, 1);
            assert_eq!(
                config_kv::Entity::find_by_id(nearby_before.id)
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap(),
                nearby_before
            );
        }
        ConfigKv::add_with_conn(&db, "multi.value", "first", false)
            .await
            .unwrap();
        ConfigKv::add_with_conn(&db, "multi.value", "second", false)
            .await
            .unwrap();
        let before = ConfigKv::get_all_with_conn(&db, "multi.value")
            .await
            .unwrap();
        assert!(
            ConfigKv::select_set_replacement_with_conn(&db, "multi.value")
                .await
                .is_err()
        );
        assert_eq!(
            ConfigKv::get_all_with_conn(&db, "multi.value")
                .await
                .unwrap(),
            before
        );
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn fix_npr_config_transaction_encryption_recheck() {
        use sea_orm::Statement;

        use crate::internal::db::{
            begin_write_transaction, write_configuration_barrier as write_real_barrier_for_fixture,
        };
        async fn receipts(
            db: &DatabaseConnection,
            table: &str,
        ) -> Option<Vec<(i64, String, String)>> {
            let exists: i64 = db
                .query_one_raw(Statement::from_sql_and_values(
                    db.get_database_backend(),
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
                    [table.into()],
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get_by_index(0)
                .unwrap();
            if exists == 0 {
                return None;
            }
            Some(
                db.query_all_raw(Statement::from_string(
                    db.get_database_backend(),
                    format!("SELECT version, name, applied_at FROM {table} ORDER BY version"),
                ))
                .await
                .unwrap()
                .into_iter()
                .map(|row| {
                    (
                        row.try_get_by_index(0).unwrap(),
                        row.try_get_by_index(1).unwrap(),
                        row.try_get_by_index(2).unwrap(),
                    )
                })
                .collect(),
            )
        }
        for spelling in ["probe.value", "PROBE.Value"] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("global.db");
            let a = schema::create_configuration_database(&path, DatabaseRole::GlobalConfig)
                .await
                .unwrap();
            let b = schema::open_configuration_database(&path, DatabaseRole::GlobalConfig)
                .await
                .unwrap();
            let barrier = schema::schema_manifest().configuration_barrier;
            ConfigKv::set_with_conn(&a, "probe.value", "original-plaintext", false)
                .await
                .unwrap();
            assert!(
                !ConfigKv::select_set_replacement_with_conn(&a, spelling)
                    .await
                    .unwrap()
                    .has_encrypted()
            );
            // Connection B commits the real state change after A's preflight,
            // before A acquires its writer lock. No sleeps or mock database.
            let change = begin_write_transaction(&b).await.unwrap();
            ConfigKv::set_with_conn(&change, "probe.value", "synthetic-new-ciphertext", true)
                .await
                .unwrap();
            change.commit().await.unwrap();
            let rows_before = config_kv::Entity::find()
                .order_by_asc(config_kv::Column::Id)
                .all(&a)
                .await
                .unwrap();
            let legacy_before = receipts(&a, "schema_versions").await;
            let scoped_before = receipts(&a, "configuration_schema_versions").await;
            let txn = begin_write_transaction(&a).await.unwrap();
            // Use the real barrier writer; this cfg(test) fixture is not an
            // additional production mutation entrypoint.
            write_real_barrier_for_fixture(&txn, DatabaseRole::GlobalConfig)
                .await
                .unwrap();
            let barrier_count: i64 = txn
                .query_one_raw(Statement::from_sql_and_values(
                    txn.get_database_backend(),
                    "SELECT COUNT(*) FROM schema_versions WHERE version = ?",
                    [barrier.version.into()],
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get_by_index(0)
                .unwrap();
            assert_eq!(
                barrier_count, 1,
                "exercise a real pending barrier write before rollback"
            );
            let error =
                ConfigKv::set_prepared_with_conn(&txn, spelling, "stale-prepared-plaintext", false)
                    .await
                    .unwrap_err();
            assert_eq!(error.to_string(), PLAINTEXT_ENCRYPTED_REPLACEMENT);
            txn.rollback().await.unwrap();
            assert_eq!(
                config_kv::Entity::find()
                    .order_by_asc(config_kv::Column::Id)
                    .all(&a)
                    .await
                    .unwrap(),
                rows_before
            );
            assert_eq!(receipts(&a, "schema_versions").await, legacy_before);
            assert_eq!(
                receipts(&a, "configuration_schema_versions").await,
                scoped_before
            );
            b.close().await.unwrap();
            a.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn npr_19_literal() {
        let temp = tempfile::tempdir().expect("isolated config database directory");
        let path = temp.path().join("config.db");
        let db = crate::internal::db::create_database(path.to_str().expect("UTF-8 database path"))
            .await
            .expect("create isolated config database");
        for (requested, nearby) in [
            (
                "probe.under_score.value",
                [
                    "probe.underXscore.value",
                    "probe.under%score.value",
                    r"probe.under\score.value",
                ],
            ),
            (
                "probe.per%cent.value",
                [
                    "probe.percent.value",
                    "probe.per_cent.value",
                    r"probe.per\cent.value",
                ],
            ),
            (
                r"probe.back\slash.value",
                [
                    "probe.backslash.value",
                    r"probe.back\\slash.value",
                    r"probe.back\other.value",
                ],
            ),
        ] {
            for (index, key) in nearby.into_iter().enumerate() {
                ConfigKv::add_with_conn(
                    &db,
                    key,
                    &format!("neighbor-byte-canary:{index}\0\n雪"),
                    index % 2 == 0,
                )
                .await
                .expect("seed distinct nearby key");
            }
            let before = config_kv::Entity::find()
                .order_by_asc(config_kv::Column::Id)
                .all(&db)
                .await
                .expect("snapshot all physical config rows");
            ConfigKv::set_with_conn(&db, requested, "new literal value", false)
                .await
                .expect("set literal key");
            let after = config_kv::Entity::find()
                .order_by_asc(config_kv::Column::Id)
                .all(&db)
                .await
                .expect("read physical config rows after set");
            assert_eq!(
                after
                    .iter()
                    .filter(|row| row.key != requested)
                    .cloned()
                    .collect::<Vec<_>>(),
                before,
                "nearby key IDs, value bytes and encryption flags must remain unchanged: {requested}"
            );
            assert_eq!(
                ConfigKv::get_all_with_conn(&db, requested)
                    .await
                    .expect("read newly inserted literal key"),
                [ConfigKvEntry {
                    key: requested.to_owned(),
                    value: "new literal value".to_owned(),
                    encrypted: false,
                }],
                "encrypted nearby keys must not promote the distinct new key"
            );
        }
        db.close().await.expect("close isolated config database");
    }

    #[tokio::test]
    async fn npr_19_case() {
        let temp = tempfile::tempdir().expect("isolated config database directory");
        let path = temp.path().join("config.db");
        let db = crate::internal::db::create_database(path.to_str().expect("UTF-8 database path"))
            .await
            .expect("create isolated config database");
        for (name, inherited, explicit) in [
            ("inherited", true, false),
            ("explicit", false, true),
            ("plaintext", false, false),
        ] {
            let aliases = [format!("CASE.{name}.Value"), format!("case.{name}.VALUE")];
            let requested = format!("CaSe.{name}.value");
            ConfigKv::add_with_conn(&db, &aliases[0], "first alias", false)
                .await
                .expect("seed first case alias");
            ConfigKv::add_with_conn(&db, &aliases[1], "second alias", inherited)
                .await
                .expect("seed second case alias");
            ConfigKv::add_with_conn(
                &db,
                &format!("case.{name}.value-extra"),
                "unrelated encrypted canary",
                true,
            )
            .await
            .expect("seed distinct neighboring key");
            let unrelated_before = config_kv::Entity::find()
                .order_by_asc(config_kv::Column::Id)
                .all(&db)
                .await
                .expect("snapshot before case replacement")
                .into_iter()
                .filter(|row| !aliases.contains(&row.key))
                .collect::<Vec<_>>();
            ConfigKv::set_with_conn(&db, &requested, "replacement", explicit)
                .await
                .expect("replace ASCII case-equivalent aliases");
            let after = config_kv::Entity::find()
                .order_by_asc(config_kv::Column::Id)
                .all(&db)
                .await
                .expect("read case replacement rows");
            assert!(after.iter().all(|row| !aliases.contains(&row.key)));
            assert_eq!(
                after
                    .into_iter()
                    .filter(|row| row.key != requested)
                    .collect::<Vec<_>>(),
                unrelated_before,
                "case replacement must retain all unrelated physical rows"
            );
            assert_eq!(
                ConfigKv::get_all_with_conn(&db, &requested)
                    .await
                    .expect("read replacement"),
                [ConfigKvEntry {
                    key: requested,
                    value: "replacement".to_owned(),
                    encrypted: inherited || explicit,
                }]
            );
        }
        db.close().await.expect("close isolated config database");
    }

    #[tokio::test]
    async fn npr_19_exact() {
        let temp = tempfile::tempdir().expect("isolated config database directory");
        let path = temp.path().join("config.db");
        let db = crate::internal::db::create_database(path.to_str().expect("UTF-8 database path"))
            .await
            .expect("create isolated config database");
        let exact_key = "case.exact.Value";
        ConfigKv::add_with_conn(&db, exact_key, "initial", false)
            .await
            .expect("seed exact row");
        ConfigKv::add_with_conn(&db, "CASE.EXACT.VALUE", "case alias must stay", true)
            .await
            .expect("seed case alias beside exact row");
        let original = config_kv::Entity::find()
            .order_by_asc(config_kv::Column::Id)
            .all(&db)
            .await
            .expect("snapshot exact overwrite fixture");
        let exact_id = original
            .iter()
            .find(|row| row.key == exact_key)
            .expect("exact fixture row")
            .id;
        for (value, requested_encrypted, expected_encrypted) in [
            ("plain update", false, 0),
            ("encrypted update", true, 1),
            ("inherited encrypted update", false, 1),
        ] {
            ConfigKv::set_with_conn(&db, exact_key, value, requested_encrypted)
                .await
                .expect("overwrite exact row");
            let after = config_kv::Entity::find()
                .order_by_asc(config_kv::Column::Id)
                .all(&db)
                .await
                .expect("read exact overwrite");
            let updated = after
                .iter()
                .find(|row| row.key == exact_key)
                .expect("updated row");
            assert_eq!(updated.id, exact_id, "exact overwrite keeps the row ID");
            assert_eq!(updated.value, value);
            assert_eq!(updated.encrypted, expected_encrypted);
            assert_eq!(
                after
                    .iter()
                    .filter(|row| row.key != exact_key)
                    .collect::<Vec<_>>(),
                original
                    .iter()
                    .filter(|row| row.key != exact_key)
                    .collect::<Vec<_>>(),
                "exact overwrite must not touch differently cased rows"
            );
        }
        let multi_key = "case.multi.Value";
        for value in ["first multi value", "second multi value"] {
            ConfigKv::add_with_conn(&db, multi_key, value, true)
                .await
                .expect("seed exact multi-value rows");
        }
        ConfigKv::add_with_conn(&db, "CASE.MULTI.VALUE", "case alias canary", false)
            .await
            .expect("seed alias beside multi-value rows");
        let before_rejection = config_kv::Entity::find()
            .order_by_asc(config_kv::Column::Id)
            .all(&db)
            .await
            .expect("snapshot before multi-value rejection");
        let error = ConfigKv::set_with_conn(&db, multi_key, "must not replace", false)
            .await
            .expect_err("exact multi-value set must be rejected");
        assert_eq!(
            error.to_string(),
            "cannot set 'case.multi.Value': 2 values exist for this key (use `unset-all` to clear)"
        );
        assert_eq!(
            config_kv::Entity::find()
                .order_by_asc(config_kv::Column::Id)
                .all(&db)
                .await
                .expect("read after multi-value rejection"),
            before_rejection,
            "refused set must preserve every row ID, value byte and encryption flag"
        );
        db.close().await.expect("close isolated config database");
    }

    /// plan-20260825 PS-06: `locate_env_for_target` tags the hit layer and
    /// `resolve_env_for_target` delegates to it, so value and layer can
    /// never disagree. Uses the process-env layer (deterministic, no DB) and
    /// an unset name against an isolated global DB for the miss path.
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn locate_env_reports_the_hit_layer_and_resolver_delegates() {
        use crate::utils::test::{ConfigDbFixture, ScopedEnvVar};

        let name = "LIBRA_PS06_LOCATE_TEST_KEY";
        let _process_probe = ScopedEnvVar::set(name, "layer-probe");
        let located = locate_env_for_target(name, LocalIdentityTarget::None)
            .await
            .expect("locate over process env");
        assert_eq!(
            located,
            Some(("layer-probe".to_string(), EnvHitLayer::ProcessEnvironment))
        );
        let resolved = resolve_env_for_target(name, LocalIdentityTarget::None)
            .await
            .expect("resolver delegates");
        assert_eq!(resolved.as_deref(), Some("layer-probe"));
        // Drops before _process_probe, which then restores the caller's value.
        let _missing_probe = ScopedEnvVar::unset(name);

        let tmp = tempfile::tempdir().expect("tempdir");
        let config_fixture = ConfigDbFixture::new().expect("create config DB fixture");
        let db = config_fixture.global_db().to_path_buf();
        let missing = locate_env_for_target(name, LocalIdentityTarget::None)
            .await
            .expect("miss path");
        assert_eq!(missing, None, "unset name must locate nowhere");

        // Repo-local and global layers, and local-over-global precedence
        // (PS-06 terra R1: swapping the two labels must turn a test red).
        let global_conn =
            crate::internal::db::create_database(db.to_str().expect("utf8 global db path"))
                .await
                .expect("create isolated global db");
        ConfigKv::set_with_conn(
            &global_conn,
            &format!("vault.env.{name}"),
            "from-global",
            false,
        )
        .await
        .expect("write global vault value");
        drop(global_conn);

        let located = locate_env_for_target(name, LocalIdentityTarget::None)
            .await
            .expect("global layer");
        assert_eq!(
            located,
            Some(("from-global".to_string(), EnvHitLayer::GlobalVault)),
            "global vault hit must carry the GlobalVault label"
        );

        let local_db = tmp.path().join("isolated-local.db");
        let local_conn =
            crate::internal::db::create_database(local_db.to_str().expect("utf8 local db path"))
                .await
                .expect("create isolated local db");
        ConfigKv::set_with_conn(
            &local_conn,
            &format!("vault.env.{name}"),
            "from-local",
            false,
        )
        .await
        .expect("write local vault value");
        drop(local_conn);

        let located = locate_env_for_target(name, LocalIdentityTarget::ExplicitDb(&local_db))
            .await
            .expect("local layer");
        assert_eq!(
            located,
            Some(("from-local".to_string(), EnvHitLayer::RepoLocalVault)),
            "repo-local must win over global and carry the RepoLocalVault label"
        );
    }

    /// plan-20260825 PS-06 terra R3: the factory's sync lookup must read the
    /// vault of the DIRECTORY it is given, not the process cwd — two sibling
    /// repositories with different keys prove the routing at the exact
    /// function the factory calls.
    #[test]
    #[serial_test::serial(env)]
    fn resolve_env_sync_for_dir_reads_the_target_repos_vault() {
        use crate::utils::test::{ConfigDbFixture, ScopedEnvVar};

        let name = "LIBRA_PS06_AB_FACTORY_KEY";
        let _probe = ScopedEnvVar::unset(name);
        let tmp = tempfile::tempdir().expect("tempdir");
        let _config_fixture = ConfigDbFixture::new().expect("create config DB fixture");
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        for (repo, value) in [("a", "from-repo-a"), ("b", "from-repo-b")] {
            let storage = tmp.path().join(repo).join(".libra");
            std::fs::create_dir_all(&storage).expect("storage dir");
            let db = storage.join(crate::utils::util::DATABASE);
            let conn = runtime
                .block_on(crate::internal::db::create_database(
                    db.to_str().expect("utf8"),
                ))
                .expect("create repo db");
            runtime
                .block_on(ConfigKv::set_with_conn(
                    &conn,
                    &format!("vault.env.{name}"),
                    value,
                    false,
                ))
                .expect("write repo vault value");
        }
        drop(runtime);

        let from_a = resolve_env_sync_for_dir(name, &tmp.path().join("a")).expect("resolve A");
        assert_eq!(from_a.as_deref(), Some("from-repo-a"));
        let from_b = resolve_env_sync_for_dir(name, &tmp.path().join("b")).expect("resolve B");
        assert_eq!(
            from_b.as_deref(),
            Some("from-repo-b"),
            "the factory chain must follow the given directory, not the cwd"
        );
    }

    async fn write_schema_version(db_path: &Path, version: i64) {
        let conn = crate::internal::db::create_database(db_path.to_str().expect("utf8 db path"))
            .await
            .expect("create config db");
        let backend = conn.get_database_backend();
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM schema_versions",
            [],
        ))
        .await
        .expect("clear schema versions");
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO schema_versions (version, name, applied_at) VALUES (?, ?, ?)",
            [
                version.into(),
                "test_future_schema".into(),
                "2026-07-15T00:00:00Z".into(),
            ],
        ))
        .await
        .expect("insert schema version");
        conn.close().await.expect("close config db");
    }

    /// P0-12 carve-out on the non-strict cascade: a global config DB whose
    /// schema is newer than this binary reads as "scope unset" instead of
    /// erroring, while any other unreadable store keeps the original error.
    /// Pins `global_config_value_at` directly so the regression cannot hide
    /// behind the CLI dispatch warning or a strict-cascade read (Codex
    /// re-review P1, 2026-07-15).
    #[tokio::test]
    async fn global_config_value_skips_future_schema_and_keeps_other_errors() {
        let temp = tempfile::tempdir().expect("create tempdir");

        let future_db = temp.path().join("future-config.db");
        let latest = crate::internal::db::migration::latest_builtin_schema_version()
            .expect("read latest schema version")
            .expect("built-in migrations have a latest version");
        write_schema_version(&future_db, latest + 1).await;
        let value = global_config_value_at(&future_db, "commit.cleanup")
            .await
            .expect("future schema must degrade to unset, not error");
        assert_eq!(value, None);

        let corrupt_db = temp.path().join("corrupt-config.db");
        std::fs::write(&corrupt_db, b"this is not a sqlite database").expect("write corrupt db");
        let error = global_config_value_at(&corrupt_db, "commit.cleanup")
            .await
            .expect_err("a corrupt global store must keep failing");
        assert!(
            !format!("{error:#}").contains("newer than this Libra binary"),
            "corruption must not be classified as future schema: {error:#}"
        );
    }

    /// The legacy `config`-table fallback answers "no value" — not
    /// `no such table: config` — when the store lacks the legacy table
    /// entirely. A store that still carries the table keeps serving its
    /// legacy rows through the same reader.
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn legacy_config_fallback_tolerates_missing_table() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let latest = crate::internal::db::migration::latest_builtin_schema_version()
            .expect("read latest schema version")
            .expect("built-in migrations have a latest version");

        // A store whose bootstrap omitted the legacy table: full canonical DB,
        // then `config` dropped and the schema version pinned at latest so the
        // migrating open cannot silently re-create it.
        let missing_table_db = temp.path().join("missing-legacy.db");
        {
            let conn =
                crate::internal::db::create_database(missing_table_db.to_str().expect("utf8 path"))
                    .await
                    .expect("create config db");
            conn.execute_raw(Statement::from_string(
                conn.get_database_backend(),
                "DROP TABLE `config`",
            ))
            .await
            .expect("drop legacy table");
            conn.close().await.expect("close config db");
        }
        // Pin the schema version at latest IN PLACE (the db already exists, so
        // `create_database` refuses it): the migrating open must not re-create
        // the dropped table through the self-heal migration.
        {
            let conn = crate::internal::db::open_connection_without_schema_management(
                missing_table_db.to_str().expect("utf8 path"),
                std::time::Duration::from_millis(200),
            )
            .await
            .expect("open db to pin schema version");
            conn.execute_raw(Statement::from_string(
                conn.get_database_backend(),
                "DELETE FROM `schema_versions`",
            ))
            .await
            .expect("clear schema versions");
            conn.execute_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                "INSERT INTO `schema_versions` (`version`, `name`, `applied_at`) VALUES (?, ?, ?)",
                [
                    latest.into(),
                    "test_missing_legacy_table".into(),
                    "2026-09-06T00:00:00Z".into(),
                ],
            ))
            .await
            .expect("pin schema version");
            conn.close().await.expect("close db");
        }

        let entry = read_config_entry_from_db_path_case_insensitive(
            &missing_table_db,
            "init.defaultBranch",
            DatabaseRole::Repository,
        )
        .await
        .expect("a missing legacy table means no legacy rows, not a lookup failure");
        assert!(entry.is_none(), "no legacy table must read as no value");

        // Control: a store that still carries the legacy table keeps serving
        // legacy rows (NULL subsection matches Git's section.variable keys).
        let legacy_db = temp.path().join("with-legacy.db");
        {
            let conn = crate::internal::db::create_database(legacy_db.to_str().expect("utf8 path"))
                .await
                .expect("create config db");
            conn.execute_raw(Statement::from_string(
                conn.get_database_backend(),
                "INSERT INTO `config` (`configuration`, `name`, `key`, `value`) \
                 VALUES ('init', NULL, 'defaultBranch', 'legacy-main')",
            ))
            .await
            .expect("insert legacy row");
            conn.close().await.expect("close config db");
        }

        let entry = read_config_entry_from_db_path_case_insensitive(
            &legacy_db,
            "init.defaultBranch",
            DatabaseRole::Repository,
        )
        .await
        .expect("legacy rows remain readable");
        assert_eq!(entry.map(|entry| entry.value), Some("legacy-main".into()));
    }

    /// Helper for the fresh-conn cascade matrix: a config DB with one
    /// `config_kv` row (optionally flagged encrypted).
    async fn write_config_db(db_path: &Path, key: &str, value: &str, encrypted: bool) {
        let conn = crate::internal::db::create_database(db_path.to_str().expect("utf8 db path"))
            .await
            .expect("create config db");
        let backend = conn.get_database_backend();
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO config_kv (key, value, encrypted) VALUES (?, ?, ?)",
            [key.into(), value.into(), (encrypted as i32).into()],
        ))
        .await
        .expect("insert config value");
        conn.close().await.expect("close config db");
    }

    async fn append_plain_config(db_path: &Path, key: &str, value: &str) {
        let conn = crate::internal::db::open_connection_without_schema_management(
            db_path.to_str().expect("utf8 db path"),
            std::time::Duration::from_millis(200),
        )
        .await
        .expect("open config db");
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "INSERT INTO config_kv (key, value, encrypted) VALUES (?, ?, 0)",
            [key.into(), value.into()],
        ))
        .await
        .expect("append config value");
        conn.close().await.expect("close config db");
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    async fn strict_subsection_snapshot_cascades_each_case_sensitive_name() {
        use crate::utils::test::ConfigDbFixture;

        let config_fixture = ConfigDbFixture::new().expect("create config DB fixture");
        let local_db = config_fixture.root().join("local.db");
        let global_db = config_fixture.global_db().to_path_buf();
        let system_db = config_fixture.system_db().to_path_buf();
        write_config_db(&local_db, "Merge.Shared.Driver", "local-shared", false).await;
        append_plain_config(&local_db, "merge.Local.driver", "local-only").await;
        write_config_db(&global_db, "merge.Shared.driver", "global-shadowed", false).await;
        append_plain_config(&global_db, "MERGE.Global.DRIVER", "global-only").await;
        append_plain_config(&global_db, "merge.local.driver", "lowercase-subsection").await;
        write_config_db(&system_db, "merge.System.driver", "system-only", false).await;
        let values = read_cascaded_subsection_values_strict(
            LocalIdentityTarget::ExplicitDb(&local_db),
            "merge",
            "driver",
        )
        .await
        .expect("read strict subsection snapshot");

        assert_eq!(
            values,
            BTreeMap::from([
                ("Global".to_string(), "global-only".to_string()),
                ("Local".to_string(), "local-only".to_string()),
                ("Shared".to_string(), "local-shared".to_string()),
                ("System".to_string(), "system-only".to_string()),
                ("local".to_string(), "lowercase-subsection".to_string()),
            ])
        );
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    async fn strict_prefix_key_snapshot_includes_all_scopes_and_legacy_rows() {
        use crate::utils::test::ConfigDbFixture;

        let config_fixture = ConfigDbFixture::new().expect("create config DB fixture");
        let local_db = config_fixture.root().join("local.db");
        let global_db = config_fixture.global_db().to_path_buf();
        let system_db = config_fixture.system_db().to_path_buf();
        write_config_db(&local_db, "MERGETOOL.local.cmd", "local-tool", false).await;
        write_config_db(
            &global_db,
            "mergetool.global.futurePreference",
            "true",
            false,
        )
        .await;
        write_config_db(&system_db, "unrelated.key", "ignored", false).await;
        {
            let conn = crate::internal::db::open_connection_without_schema_management(
                system_db.to_str().expect("utf8 system db path"),
                std::time::Duration::from_millis(200),
            )
            .await
            .expect("open system db");
            conn.execute_raw(Statement::from_string(
                conn.get_database_backend(),
                "INSERT INTO `config` (`configuration`, `name`, `key`, `value`) VALUES ('mergetool', 'legacy', 'path', '/usr/bin/legacy-tool')",
            ))
            .await
            .expect("insert legacy mergetool key");
            conn.close().await.expect("close system db");
        }
        let keys = read_cascaded_config_keys_by_prefix_strict(
            LocalIdentityTarget::ExplicitDb(&local_db),
            "mergetool.",
        )
        .await
        .expect("read prefix key snapshot");

        assert_eq!(
            keys,
            BTreeSet::from([
                "MERGETOOL.local.cmd".to_string(),
                "mergetool.global.futurePreference".to_string(),
                "mergetool.legacy.path".to_string(),
            ])
        );
    }

    async fn max_schema_version(db_path: &Path) -> i64 {
        let conn = crate::internal::db::open_connection_without_schema_management(
            db_path.to_str().expect("utf8 db path"),
            std::time::Duration::from_millis(200),
        )
        .await
        .expect("open db");
        let backend = conn.get_database_backend();
        let row = conn
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT MAX(version) AS v FROM schema_versions",
                [],
            ))
            .await
            .expect("query schema version")
            .expect("schema_versions row");
        row.try_get::<Option<i64>>("", "v")
            .expect("read version column")
            .expect("non-empty schema_versions")
    }

    /// W5-09 / Codex r12: the fresh-connection best-effort cascade pins the
    /// full failure-isolation matrix — only a scope that PROVABLY has no
    /// value falls through, and nothing on this READ path may mutate the
    /// store (no migration on open).
    #[tokio::test]
    async fn cascaded_fresh_read_matches_variable_case_insensitively() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let local = temp.path().join("local.db");
        let global = temp.path().join("global.db");
        write_config_db(&local, "core.attributesfile", "/local/attributes", false).await;
        write_config_db(&global, "core.attributesFile", "/global/attributes", false).await;
        assert_eq!(
            read_cascaded_fresh_conn_at(Some(&local), Some(&global), "core.attributesFile").await,
            Some("/local/attributes".to_string()),
            "case-insensitive local key wins"
        );
        assert_eq!(
            read_cascaded_fresh_conn_at(None, Some(&global), "core.attributesFile").await,
            Some("/global/attributes".to_string()),
            "case-insensitive global key"
        );
    }

    #[tokio::test]
    async fn fresh_conn_cascade_pins_precedence_and_failure_isolation() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let key = "core.excludesFile";

        let global_db = temp.path().join("global.db");
        write_config_db(&global_db, key, "/global/excludes", false).await;

        // (1) Local value wins over global.
        let local_db = temp.path().join("local-value.db");
        write_config_db(&local_db, key, "/local/excludes", false).await;
        assert_eq!(
            read_cascaded_fresh_conn_at(Some(&local_db), Some(&global_db), key).await,
            Some("/local/excludes".to_string()),
            "local value must win"
        );

        // (2) Local file absent → global answers.
        let missing = temp.path().join("no-such.db");
        assert_eq!(
            read_cascaded_fresh_conn_at(Some(&missing), Some(&global_db), key).await,
            Some("/global/excludes".to_string()),
            "an absent local store falls through"
        );

        // (3) Local key absent → global answers.
        let local_other = temp.path().join("local-other-key.db");
        write_config_db(&local_other, "core.attributesFile", "/x", false).await;
        assert_eq!(
            read_cascaded_fresh_conn_at(Some(&local_other), Some(&global_db), key).await,
            Some("/global/excludes".to_string()),
            "a missing key falls through"
        );

        // (4) Local empty-after-trim → global answers (trim semantics).
        let local_empty = temp.path().join("local-empty.db");
        write_config_db(&local_empty, key, "   ", false).await;
        assert_eq!(
            read_cascaded_fresh_conn_at(Some(&local_empty), Some(&global_db), key).await,
            Some("/global/excludes".to_string()),
            "an empty value is missing, not a veto"
        );

        // (5) ENCRYPTED local entry terminates the cascade: global must NOT
        // override a local scope that holds (unusable) state.
        let local_encrypted = temp.path().join("local-encrypted.db");
        write_config_db(&local_encrypted, key, "deadbeef", true).await;
        assert_eq!(
            read_cascaded_fresh_conn_at(Some(&local_encrypted), Some(&global_db), key).await,
            None,
            "an encrypted local entry must not fall through to global"
        );

        // (6) A local store that exists but cannot be read terminates the
        // cascade — a failing local scope never lets global answer for it.
        let local_corrupt = temp.path().join("local-corrupt.db");
        std::fs::write(&local_corrupt, b"this is not a sqlite database").expect("write corrupt db");
        assert_eq!(
            read_cascaded_fresh_conn_at(Some(&local_corrupt), Some(&global_db), key).await,
            None,
            "a corrupt local store must not fall through to global"
        );

        // (7) No local scope at all (outside a repo) → global answers; and
        // with no global either, the lookup is None.
        assert_eq!(
            read_cascaded_fresh_conn_at(None, Some(&global_db), key).await,
            Some("/global/excludes".to_string())
        );
        assert_eq!(read_cascaded_fresh_conn_at(None, None, key).await, None);

        // Windows maps a file used as a parent component to NotFound, so the
        // ENOTDIR metadata-error distinction is covered on Unix only.
        #[cfg(unix)]
        {
            // (8) A local path whose existence cannot even be DETERMINED
            // (metadata error: ENOTDIR from a file used as a directory) is
            // Unusable, not Absent: global must not answer for it (Codex r13:
            // `exists()` would have swallowed this into false/Absent).
            let not_a_dir = temp.path().join("plain-file");
            std::fs::write(&not_a_dir, b"just a file").expect("write plain file");
            let unreachable_db = not_a_dir.join("config.db");
            assert_eq!(
                read_cascaded_fresh_conn_at(Some(&unreachable_db), Some(&global_db), key).await,
                None,
                "a metadata error on the local store must not fall through to global"
            );
        }
    }

    /// W5-09 / Codex r12: the fresh-conn reader must not apply pending
    /// migrations on open — reading through it leaves `schema_versions`
    /// exactly as found (the 200 ms busy-timeout open would otherwise race
    /// concurrent writers with a half-applied migration).
    #[tokio::test]
    async fn fresh_conn_reader_does_not_migrate_on_open() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let key = "core.excludesFile";
        let db = temp.path().join("pending-migration.db");
        write_config_db(&db, key, "/kept/excludes", false).await;

        // Roll the version stamp BACK so a migrating open would have pending
        // work to apply (the runner would bump MAX(version) right back).
        let conn = crate::internal::db::open_connection_without_schema_management(
            db.to_str().expect("utf8 db path"),
            std::time::Duration::from_millis(200),
        )
        .await
        .expect("open db");
        let backend = conn.get_database_backend();
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM schema_versions WHERE version = (SELECT MAX(version) FROM schema_versions)",
            [],
        ))
        .await
        .expect("drop latest schema stamp");
        let downgraded = max_schema_version(&db).await;
        conn.close().await.expect("close db");

        assert_eq!(
            read_cascaded_fresh_conn_at(Some(&db), None, key).await,
            Some("/kept/excludes".to_string()),
            "the value stays readable without migrating"
        );
        assert_eq!(
            max_schema_version(&db).await,
            downgraded,
            "the read must not have applied pending migrations"
        );
    }

    // ── ADR-GCX-01: global config path resolution ──

    #[test]
    fn config_dir_from_ignores_relative_xdg_and_missing_home() {
        use std::{ffi::OsStr, path::PathBuf};

        assert_eq!(config_dir_from(None, None), None);
        let absolute_xdg = if cfg!(windows) {
            PathBuf::from(r"C:\xdg")
        } else {
            PathBuf::from("/xdg")
        };
        assert_eq!(
            config_dir_from(None, Some(absolute_xdg.as_os_str())),
            Some((
                absolute_xdg.join("libra"),
                GlobalConfigPathSource::XdgConfigHome,
            ))
        );
        assert_eq!(
            config_dir_from(Some(PathBuf::from("/home/u")), Some(OsStr::new("relative"))),
            Some((
                PathBuf::from("/home/u/.config/libra"),
                GlobalConfigPathSource::HomeConfig,
            ))
        );
        assert_eq!(
            config_dir_from(Some(PathBuf::from("/home/u")), Some(OsStr::new(""))),
            Some((
                PathBuf::from("/home/u/.config/libra"),
                GlobalConfigPathSource::HomeConfig,
            ))
        );
    }

    #[test]
    #[serial_test::serial(env)]
    fn global_config_resolution_prefers_legacy_then_new_then_xdg_then_env() {
        use crate::utils::test::ScopedEnvVar;

        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        std::fs::create_dir_all(&home).expect("home dir");
        std::fs::create_dir_all(xdg.join("libra")).expect("xdg dir");

        let _env = ScopedEnvVar::unset("LIBRA_CONFIG_GLOBAL_DB");
        let _home = ScopedEnvVar::set("HOME", &home);
        let _profile = ScopedEnvVar::set("USERPROFILE", &home);
        let _xdg_unset = ScopedEnvVar::unset("XDG_CONFIG_HOME");

        // Fresh home: the XDG-style default under <home>/.config/libra.
        let fresh = global_config_resolution().expect("fresh resolution");
        assert_eq!(
            fresh.path,
            home.join(".config").join("libra").join("config.db")
        );
        assert_eq!(fresh.source, GlobalConfigPathSource::HomeConfig);
        assert!(!fresh.migration_pending);
        assert!(!fresh.new_exists);

        // Legacy-only: the legacy file stays active and migration is pending.
        std::fs::create_dir_all(home.join(".libra")).expect("legacy dir");
        let legacy = home.join(".libra").join("config.db");
        std::fs::write(&legacy, b"legacy").expect("legacy db");
        let pending = global_config_resolution().expect("pending resolution");
        assert_eq!(pending.path, legacy);
        assert_eq!(pending.source, GlobalConfigPathSource::LegacyHome);
        assert!(pending.migration_pending);
        assert!(pending.legacy_exists);

        // Once the new-layout file exists it wins and migration is not pending.
        let new_config_dir = home.join(".config").join("libra");
        std::fs::create_dir_all(&new_config_dir).expect("new config dir");
        std::fs::write(new_config_dir.join("config.db"), b"new").expect("new db");
        let migrated = global_config_resolution().expect("migrated resolution");
        assert_eq!(migrated.path, new_config_dir.join("config.db"));
        assert_eq!(migrated.source, GlobalConfigPathSource::HomeConfig);
        assert!(!migrated.migration_pending);

        // XDG set, but its database missing while legacy exists: the legacy
        // file stays active (one file, no split state) until migration.
        let _xdg = ScopedEnvVar::set("XDG_CONFIG_HOME", &xdg);
        let xdg_pending = global_config_resolution().expect("xdg pending resolution");
        assert_eq!(xdg_pending.path, legacy);
        assert_eq!(xdg_pending.source, GlobalConfigPathSource::LegacyHome);
        assert!(xdg_pending.migration_pending);

        // Once the XDG database exists it wins over both legacy and home.
        std::fs::write(xdg.join("libra").join("config.db"), b"xdg").expect("xdg db");
        let xdg_resolution = global_config_resolution().expect("xdg resolution");
        assert_eq!(xdg_resolution.path, xdg.join("libra").join("config.db"));
        assert_eq!(xdg_resolution.source, GlobalConfigPathSource::XdgConfigHome);
        assert!(!xdg_resolution.migration_pending);

        // A relative XDG_CONFIG_HOME is ignored per the XDG basedir spec.
        let _xdg_relative = ScopedEnvVar::set("XDG_CONFIG_HOME", "relative-config");
        let relative = global_config_resolution().expect("relative xdg resolution");
        assert_eq!(relative.source, GlobalConfigPathSource::HomeConfig);
        assert_eq!(relative.path, new_config_dir.join("config.db"));

        // LIBRA_CONFIG_GLOBAL_DB wins verbatim and never migrates.
        let override_path = tmp.path().join("custom").join("config.db");
        let _override = ScopedEnvVar::set("LIBRA_CONFIG_GLOBAL_DB", &override_path);
        let overridden = global_config_resolution().expect("env resolution");
        assert_eq!(overridden.path, override_path);
        assert_eq!(overridden.source, GlobalConfigPathSource::EnvOverride);
        assert!(!overridden.migration_pending);
    }

    #[test]
    #[serial_test::serial(env)]
    fn global_config_resolution_does_not_fall_back_to_legacy_when_new_path_is_uninspectable() {
        use crate::utils::test::ScopedEnvVar;

        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let config_parent = home.join(".config");
        std::fs::create_dir_all(&config_parent).expect("create config parent");
        // A file where the `libra` config directory belongs makes the new
        // database path uninspectable (ENOTDIR on Unix, NotFound on Windows).
        std::fs::write(config_parent.join("libra"), b"blocking file")
            .expect("write blocking config parent");
        let legacy = home.join(".libra").join("config.db");
        std::fs::create_dir_all(legacy.parent().expect("legacy parent"))
            .expect("create legacy dir");
        std::fs::write(&legacy, b"legacy").expect("write legacy config");

        let _env = ScopedEnvVar::unset("LIBRA_CONFIG_GLOBAL_DB");
        let _home = ScopedEnvVar::set("HOME", &home);
        let _profile = ScopedEnvVar::set("USERPROFILE", &home);
        let _xdg = ScopedEnvVar::unset("XDG_CONFIG_HOME");

        let resolution = global_config_resolution().expect("global config resolution");
        assert_eq!(
            resolution.path,
            home.join(".config").join("libra").join("config.db"),
            "an uninspectable new layout must fail closed on the new path"
        );
        assert_eq!(resolution.source, GlobalConfigPathSource::HomeConfig);
        assert!(
            !resolution.migration_pending,
            "the legacy downgrade backup must not be revived"
        );
    }

    #[test]
    fn legacy_global_config_notice_mentions_both_paths_and_only_fires_when_pending() {
        let resolution = GlobalConfigResolution {
            path: std::path::PathBuf::from("/home/u/.libra/config.db"),
            source: GlobalConfigPathSource::LegacyHome,
            new_path: Some(std::path::PathBuf::from("/home/u/.config/libra/config.db")),
            new_exists: false,
            legacy_path: Some(std::path::PathBuf::from("/home/u/.libra/config.db")),
            legacy_exists: true,
            migration_pending: true,
        };
        let notice = legacy_global_config_notice(&resolution).expect("pending notice");
        assert!(
            notice.contains("/home/u/.libra/config.db")
                && notice.contains("/home/u/.config/libra/config.db"),
            "notice must name both paths: {notice}"
        );

        let migrated = GlobalConfigResolution {
            migration_pending: false,
            ..resolution
        };
        assert!(legacy_global_config_notice(&migrated).is_none());
    }

    /// FM-03 (ADR-FM-04, M-CFG K1/K6/K7): the pure `core.fileMode` resolver.
    #[test]
    fn resolve_core_file_mode_default_case_and_invalid() {
        // K1/K7: absent value defaults by platform.
        assert_eq!(super::resolve_core_file_mode(None), Ok(cfg!(unix)));
        // Case-insensitive Git booleans.
        for value in ["true", "TRUE", "Yes", "on", "1"] {
            assert_eq!(
                super::resolve_core_file_mode(Some(value)),
                Ok(true),
                "{value}"
            );
        }
        for value in ["false", "FALSE", "No", "off", "0"] {
            assert_eq!(
                super::resolve_core_file_mode(Some(value)),
                Ok(false),
                "{value}"
            );
        }
        // K6: invalid values fail closed with the commit.verbose message shape.
        assert_eq!(
            super::resolve_core_file_mode(Some("notabool")),
            Err("bad boolean config value 'notabool' for 'core.filemode'".to_string())
        );
    }

    #[test]
    fn resolve_core_symlinks_default_case_and_invalid() {
        assert_eq!(super::resolve_core_symlinks(None), Ok(cfg!(unix)));
        for value in ["true", "TRUE", "Yes", "on", "1"] {
            assert_eq!(
                super::resolve_core_symlinks(Some(value)),
                Ok(true),
                "{value}"
            );
        }
        for value in ["false", "FALSE", "No", "off", "0"] {
            assert_eq!(
                super::resolve_core_symlinks(Some(value)),
                Ok(false),
                "{value}"
            );
        }
        assert_eq!(
            super::resolve_core_symlinks(Some("notabool")),
            Err("bad boolean config value 'notabool' for 'core.symlinks'".to_string())
        );
    }

    #[test]
    fn resolve_core_protect_ntfs_default_case_and_invalid() {
        assert_eq!(super::resolve_core_protect_ntfs(None), Ok(cfg!(windows)));
        for value in ["true", "TRUE", "Yes", "yes", "on", "1"] {
            assert_eq!(
                super::resolve_core_protect_ntfs(Some(value)),
                Ok(true),
                "{value}"
            );
        }
        for value in ["false", "FALSE", "No", "no", "off", "0"] {
            assert_eq!(
                super::resolve_core_protect_ntfs(Some(value)),
                Ok(false),
                "{value}"
            );
        }
        assert_eq!(
            super::resolve_core_protect_ntfs(Some("notabool")),
            Err("bad boolean config value 'notabool' for 'core.protectntfs'".to_string())
        );
    }

    #[test]
    fn resolve_core_longpaths_default_case_and_invalid() {
        assert_eq!(super::resolve_core_longpaths(None), Ok(false));
        for value in ["true", "TRUE", "Yes", "yes", "on", "1"] {
            assert_eq!(
                super::resolve_core_longpaths(Some(value)),
                Ok(true),
                "{value}"
            );
        }
        for value in ["false", "FALSE", "No", "no", "off", "0"] {
            assert_eq!(
                super::resolve_core_longpaths(Some(value)),
                Ok(false),
                "{value}"
            );
        }
        assert_eq!(
            super::resolve_core_longpaths(Some("notabool")),
            Err("bad boolean config value 'notabool' for 'core.longpaths'".to_string())
        );
    }

    #[tokio::test]
    async fn config_kv_list_and_regexp_preserve_insertion_order() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let db_path = temp.path().join("config.db");
        let db = crate::internal::db::create_database(db_path.to_str().expect("utf8 path"))
            .await
            .expect("create config db");
        for key in ["zz.key", "aa.key", "mm.key"] {
            ConfigKv::add_with_conn(&db, key, "val", false)
                .await
                .expect("add key");
        }
        let list_entries = ConfigKv::list_all_with_conn(&db)
            .await
            .expect("list_all_with_conn");
        let list_keys: Vec<String> = list_entries.into_iter().map(|e| e.key).collect();
        assert_eq!(list_keys, vec!["zz.key", "aa.key", "mm.key"]);

        let re_entries = ConfigKv::get_regexp_with_conn(&db, r"\.key$")
            .await
            .expect("get_regexp_with_conn");
        let re_keys: Vec<String> = re_entries.into_iter().map(|e| e.key).collect();
        assert_eq!(re_keys, vec!["zz.key", "aa.key", "mm.key"]);
        db.close().await.expect("close db");
    }

    /// `RB-13` AC3 & AC4: verify repository `ConfigKv` on pure `Redb`, `GlobalConfig`
    /// & `SystemConfig` `ADR-RB-02` #2 dispatch (fail-closed on unmigrated SQLite
    /// under `Redb` runtime instead of returning empty config), and `vault.rs` KV
    /// access via `ConfigStore` while preserving `.libra/vault.db` isolation.
    #[cfg(feature = "storage-redb")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(cwd, env)]
    async fn redb_config_cascade_global_system_fallback_and_vault_kv() {
        use crate::{
            internal::vault,
            storage::{
                StorageBackendKind, config_store::open_or_create_locked_config_scope_for_write,
                runtime::init_redb_repository_storage,
            },
            utils::test::ChangeDirGuard,
        };

        let tmp = tempfile::tempdir().expect("create tempdir");
        let repo_root = tmp.path().join("repo");
        let dot_libra = repo_root.join(".libra");
        std::fs::create_dir_all(dot_libra.join("objects")).expect("mkdir objects");
        let _paths = init_redb_repository_storage(&dot_libra)
            .await
            .expect("init pure redb repo");
        let _guard = ChangeDirGuard::new(&repo_root);

        // 1. Repository ConfigKv read/write on pure redb (zero libra.db).
        ConfigKv::set("user.name", "redb-dev", false)
            .await
            .expect("set user.name on redb");
        ConfigKv::set("user.email", "redb@example.com", false)
            .await
            .expect("set user.email on redb");
        assert_eq!(
            ConfigKv::get("user.name")
                .await
                .expect("get user.name")
                .map(|e| e.value),
            Some("redb-dev".to_string())
        );

        // 2. Vault KV helper routes through ConfigStore without touching vault.db.
        let cfg_rw = crate::storage::runtime::open_current_repo_config_store_read_write()
            .await
            .expect("open redb config store rw");
        vault::restore_cfg_value_with_store(
            cfg_rw.as_ref(),
            "vault.gpg.generated_key_name",
            Some("libra-signing-test".to_string()),
        )
        .await
        .expect("write vault key via ConfigStore");
        assert_eq!(
            vault::read_cfg_value_with_store(cfg_rw.as_ref(), "vault.gpg.generated_key_name").await,
            Some("libra-signing-test".to_string())
        );
        assert!(
            !dot_libra.join("vault.db").exists(),
            "vault KV ConfigStore path must not touch or synthesize vault.db"
        );
        assert!(
            !dot_libra.join("libra.db").exists(),
            "redb config ops must never create libra.db"
        );

        // 3. GlobalConfig & SystemConfig ADR-RB-02 #2 dispatch under Redb runtime:
        //    (a) Fresh redb scope writes and reads cleanly.
        let global_dir = tmp.path().join("global-redb");
        let system_dir = tmp.path().join("system-redb");
        std::fs::create_dir_all(&global_dir).expect("mkdir global");
        std::fs::create_dir_all(&system_dir).expect("mkdir system");
        {
            let g_scope = open_or_create_locked_config_scope_for_write(
                &global_dir,
                DatabaseRole::GlobalConfig,
                StorageBackendKind::Redb,
                crate::storage::DEFAULT_CONFIG_SCOPE_LOCK_TIMEOUT,
            )
            .await
            .expect("create global redb config scope");
            g_scope
                .store()
                .set("core.editor", "hx", false)
                .await
                .expect("set global core.editor");
        }
        assert_eq!(
            ConfigKv::get_in_config_scope(
                &global_dir,
                DatabaseRole::GlobalConfig,
                StorageBackendKind::Redb,
                "core.editor",
            )
            .await
            .expect("read global redb scope")
            .map(|e| e.value),
            Some("hx".to_string())
        );

        //    (b) Unmigrated legacy SQLite `config.db` under Redb runtime follows
        //        `ADR-RB-02` #2 Branch B:
        //        - Pure `storage-redb`: fail closed `LBR-CLI-003` (never empty).
        //        - Dual-feature (`storage-sqlite` + `storage-redb`): transparent
        //          read-only fallback on a valid legacy `config.db`, write reject
        //          `LBR-CLI-003`, and fail-closed `LBR-IO-001` on corrupt `config.db`.
        #[cfg(not(feature = "storage-sqlite"))]
        {
            let unmigrated_sys = tmp.path().join("system-legacy-sqlite");
            std::fs::create_dir_all(&unmigrated_sys).expect("mkdir unmigrated system");
            std::fs::write(unmigrated_sys.join("config.db"), b"SQLite format 3\0")
                .expect("seed db");
            let err = ConfigKv::get_in_config_scope(
                &unmigrated_sys,
                DatabaseRole::SystemConfig,
                StorageBackendKind::Redb,
                "core.editor",
            )
            .await
            .expect_err("pure-redb runtime must fail closed on unmigrated SQLite SystemConfig");
            assert_eq!(err.stable_code_str(), "LBR-CLI-003");
        }
        #[cfg(feature = "storage-sqlite")]
        {
            use crate::storage::{
                ConfigStore as _,
                config_store::{config_redb_path_in_scope_dir, config_sqlite_path_in_scope_dir},
                sqlite::SqliteConfigStore,
            };

            let unmigrated_sys = tmp.path().join("system-legacy-sqlite");
            std::fs::create_dir_all(&unmigrated_sys).expect("mkdir unmigrated system");
            {
                let seed = SqliteConfigStore::create(
                    config_sqlite_path_in_scope_dir(&unmigrated_sys),
                    DatabaseRole::SystemConfig,
                )
                .await
                .expect("seed legacy sqlite system config");
                seed.set("core.editor", "nano", false)
                    .await
                    .expect("seed system core.editor");
            }
            assert_eq!(
                ConfigKv::get_in_config_scope(
                    &unmigrated_sys,
                    DatabaseRole::SystemConfig,
                    StorageBackendKind::Redb,
                    "core.editor",
                )
                .await
                .expect(
                    "dual-feature redb runtime must fall back read-only to legacy SQLite SystemConfig"
                )
                .map(|e| e.value),
                Some("nano".to_string())
            );
            assert!(
                !config_redb_path_in_scope_dir(&unmigrated_sys).exists(),
                "read-only fallback must not synthesize config.redb"
            );
            let write_err = open_or_create_locked_config_scope_for_write(
                &unmigrated_sys,
                DatabaseRole::SystemConfig,
                StorageBackendKind::Redb,
                crate::storage::DEFAULT_CONFIG_SCOPE_LOCK_TIMEOUT,
            )
            .await
            .expect_err("redb runtime write must fail closed on unmigrated SQLite SystemConfig");
            assert_eq!(write_err.stable_code_str(), "LBR-CLI-003");

            let corrupt_sys = tmp.path().join("system-corrupt-sqlite");
            std::fs::create_dir_all(&corrupt_sys).expect("mkdir corrupt system");
            std::fs::write(corrupt_sys.join("config.db"), b"SQLite format 3\0")
                .expect("seed corrupt db");
            let corrupt_err = ConfigKv::get_in_config_scope(
                &corrupt_sys,
                DatabaseRole::SystemConfig,
                StorageBackendKind::Redb,
                "core.editor",
            )
            .await
            .expect_err("corrupt legacy SQLite SystemConfig must fail closed, never return empty");
            assert_eq!(corrupt_err.stable_code_str(), "LBR-IO-001");
        }
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    async fn cascaded_values_strict_preserves_layer_order() {
        use crate::{internal::db::create_database, utils::test::ScopedEnvVar};

        let tmp = tempfile::tempdir().expect("create tempdir");
        let sys_path = tmp.path().join("system.db");
        let glb_path = tmp.path().join("global.db");
        let loc_path = tmp.path().join("local.db");

        let sys_db = create_database(sys_path.to_str().expect("sys utf8"))
            .await
            .expect("create sys db");
        ConfigKv::add_with_conn(&sys_db, "format.headers", "s1", false)
            .await
            .expect("add s1");
        sys_db.close().await.expect("close sys db");

        let glb_db = create_database(glb_path.to_str().expect("glb utf8"))
            .await
            .expect("create glb db");
        ConfigKv::add_with_conn(&glb_db, "format.headers", "g2", false)
            .await
            .expect("add g2");
        ConfigKv::add_with_conn(&glb_db, "format.headers", "g1", false)
            .await
            .expect("add g1");
        glb_db.close().await.expect("close glb db");

        let loc_db = create_database(loc_path.to_str().expect("loc utf8"))
            .await
            .expect("create loc db");
        ConfigKv::add_with_conn(&loc_db, "format.headers", "l2", false)
            .await
            .expect("add l2");
        ConfigKv::add_with_conn(&loc_db, "format.headers", "l1", false)
            .await
            .expect("add l1");
        loc_db.close().await.expect("close loc db");

        let _sys_env = ScopedEnvVar::set("LIBRA_CONFIG_SYSTEM_DB", &sys_path);
        let _glb_env = ScopedEnvVar::set("LIBRA_CONFIG_GLOBAL_DB", &glb_path);

        let values = read_cascaded_config_values_strict(
            LocalIdentityTarget::ExplicitDb(&loc_path),
            "format.headers",
        )
        .await
        .expect("read cascaded values");
        assert_eq!(values, vec!["s1", "g2", "g1", "l2", "l1"]);

        // An explicit GIT_CONFIG_GLOBAL INI replaces the global DB for reads
        // and strips a leading UTF-8 BOM before parsing.
        let git_global = tmp.path().join("custom.gitconfig");
        std::fs::write(
            &git_global,
            b"\xEF\xBB\xBF[format]\nheaders = g3\n[demo]\nkey = custom\n",
        )
        .expect("write custom GIT_CONFIG_GLOBAL");
        let git_global_env = ScopedEnvVar::set("GIT_CONFIG_GLOBAL", &git_global);
        let values = read_cascaded_config_values_strict(
            LocalIdentityTarget::ExplicitDb(&loc_path),
            "format.headers",
        )
        .await
        .expect("read values from GIT_CONFIG_GLOBAL");
        assert_eq!(values, vec!["s1", "g3", "l2", "l1"]);
        assert_eq!(
            read_cascaded_config_value_fail_closed(
                LocalIdentityTarget::ExplicitDb(&loc_path),
                "demo.key",
            )
            .await
            .expect("fail-closed global INI read"),
            Some("custom".to_string())
        );
        drop(git_global_env);

        // The platform null device disables the global scope completely.
        let null_device = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let git_global_null = ScopedEnvVar::set("GIT_CONFIG_GLOBAL", null_device);
        let values = read_cascaded_config_values_strict(
            LocalIdentityTarget::ExplicitDb(&loc_path),
            "format.headers",
        )
        .await
        .expect("read values with disabled global scope");
        assert_eq!(values, vec!["s1", "l2", "l1"]);
        assert_eq!(
            read_cascaded_config_value_fail_closed(
                LocalIdentityTarget::ExplicitDb(&loc_path),
                "demo.key",
            )
            .await
            .expect("fail-closed disabled global read"),
            None
        );
        drop(git_global_null);

        // GIT_CONFIG_SYSTEM shares the same null-device/disable contract.
        let git_system_null = ScopedEnvVar::set("GIT_CONFIG_SYSTEM", null_device);
        let values = read_cascaded_config_values_strict(
            LocalIdentityTarget::ExplicitDb(&loc_path),
            "format.headers",
        )
        .await
        .expect("read values with disabled system scope");
        assert_eq!(values, vec!["g2", "g1", "l2", "l1"]);
        drop(git_system_null);

        #[cfg(windows)]
        {
            let _git_global_device = ScopedEnvVar::set("GIT_CONFIG_GLOBAL", r"\\.\NUL");
            let values = read_cascaded_config_values_strict(
                LocalIdentityTarget::ExplicitDb(&loc_path),
                "format.headers",
            )
            .await
            .expect("read values with Windows device global scope");
            assert_eq!(values, vec!["s1", "l2", "l1"]);
        }

        // Preserve worktree config DB coverage inside this already-registered
        // serial(env) test so tests/SRC_SERIAL_REGISTRY.tsv stays untouched.
        {
            use crate::{internal::db::create_database, utils::test::ScopedEnvVar};

            async fn read_worktree_pager(db_path: &Path) -> Result<Option<String>> {
                Ok(read_config_entry_from_db_path_case_insensitive(
                    db_path,
                    "core.pager",
                    DatabaseRole::GlobalConfig,
                )
                .await?
                .map(|entry| entry.value))
            }

            let tmp = tempfile::tempdir().expect("create tempdir");
            let worktree_dir = tmp.path().join("config-worktree");
            std::fs::create_dir_all(&worktree_dir).expect("create worktree config dir");
            let worktree_db = worktree_dir.join(crate::storage::CONFIG_SQLITE_FILE_NAME);
            let db = create_database(worktree_db.to_str().expect("utf8 worktree db path"))
                .await
                .expect("create worktree config db");
            ConfigKv::add_with_conn(&db, "core.pager", "worktree-pager", false)
                .await
                .expect("seed worktree core.pager");
            db.close().await.expect("close worktree config db");

            let git_global = tmp.path().join("global.gitconfig");
            std::fs::write(&git_global, "[core]\n\tpager = global-pager\n")
                .expect("write GIT_CONFIG_GLOBAL INI");

            for (label, value) in [("empty", PathBuf::new()), ("INI", git_global.clone())] {
                let _guard = ScopedEnvVar::set("GIT_CONFIG_GLOBAL", &value);
                assert_eq!(
                    read_worktree_pager(&worktree_db)
                        .await
                        .expect("read worktree config with GIT_CONFIG_GLOBAL set"),
                    Some("worktree-pager".to_string()),
                    "GIT_CONFIG_GLOBAL={label} must not intercept or override the worktree config DB"
                );
            }

            std::fs::write(&worktree_db, b"corrupt-worktree-config")
                .expect("corrupt worktree config db");
            for (label, value) in [("empty", PathBuf::new()), ("INI", git_global.clone())] {
                let _guard = ScopedEnvVar::set("GIT_CONFIG_GLOBAL", &value);
                read_worktree_pager(&worktree_db).await.expect_err(
                    "corrupt worktree config DB must fail closed despite GIT_CONFIG_GLOBAL",
                );
                assert!(
                    is_worktree_config_db_path(&worktree_db),
                    "config-worktree directory path must be recognized ({label})"
                );
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    async fn cascaded_values_strict_reports_read_failure() {
        use crate::{internal::db::create_database, utils::test::ScopedEnvVar};

        let tmp = tempfile::tempdir().expect("create tempdir");
        let sys_path = tmp.path().join("system.db");
        let glb_dir = tmp.path().join("global-is-a-dir");
        let loc_path = tmp.path().join("local.db");
        std::fs::create_dir_all(&glb_dir).expect("mkdir global dir");

        let sys_db = create_database(sys_path.to_str().expect("sys utf8"))
            .await
            .expect("create sys db");
        ConfigKv::add_with_conn(&sys_db, "format.headers", "s1", false)
            .await
            .expect("add s1");
        sys_db.close().await.expect("close sys db");

        let loc_db = create_database(loc_path.to_str().expect("loc utf8"))
            .await
            .expect("create loc db");
        ConfigKv::add_with_conn(&loc_db, "format.headers", "l1", false)
            .await
            .expect("add l1");
        loc_db.close().await.expect("close loc db");

        let _sys_env = ScopedEnvVar::set("LIBRA_CONFIG_SYSTEM_DB", &sys_path);
        let _glb_env = ScopedEnvVar::set("LIBRA_CONFIG_GLOBAL_DB", &glb_dir);

        let err = read_cascaded_config_values_strict(
            LocalIdentityTarget::ExplicitDb(&loc_path),
            "format.headers",
        )
        .await
        .expect_err("unreadable global db must return Err");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("format.headers"),
            "error must name the unreadable config key: {rendered}"
        );
    }

    #[tokio::test]
    async fn cascaded_entries_strict_preserves_multi_key_write_and_layer_order() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("create tempdir");
        let sys_path = tmp.path().join("system.db");
        let glb_path = tmp.path().join("global.db");
        let loc_path = tmp.path().join("local.db");

        let sys_db = create_database(sys_path.to_str().expect("sys utf8"))
            .await
            .expect("create sys db");
        ConfigKv::add_with_conn(&sys_db, "format.cc", "sys-cc", false)
            .await
            .expect("add sys-cc");
        sys_db.close().await.expect("close sys db");

        let glb_db = create_database(glb_path.to_str().expect("glb utf8"))
            .await
            .expect("create glb db");
        ConfigKv::add_with_conn(&glb_db, "format.headers", "X-Glb: 1", false)
            .await
            .expect("add glb hdr");
        ConfigKv::add_with_conn(&glb_db, "format.to", "glb-to", false)
            .await
            .expect("add glb to");
        glb_db.close().await.expect("close glb db");

        let loc_db = create_database(loc_path.to_str().expect("loc utf8"))
            .await
            .expect("create loc db");
        ConfigKv::add_with_conn(&loc_db, "format.to", "T1 <t1@example.com>", false)
            .await
            .expect("add T1");
        ConfigKv::add_with_conn(&loc_db, "Format.Headers", "To: H <h@example.com>", false)
            .await
            .expect("add H");
        ConfigKv::add_with_conn(&loc_db, "format.TO", "T2 <t2@example.com>", false)
            .await
            .expect("add T2");
        loc_db.close().await.expect("close loc db");

        let entries = read_cascaded_config_entries_strict_from_sources(
            LocalIdentityTarget::ExplicitDb(&loc_path),
            Some(&glb_path),
            Some(&sys_path),
            &["format.headers", "format.to", "format.cc"],
        )
        .await
        .expect("read cascaded entries");

        assert_eq!(
            entries,
            vec![
                ("format.cc".to_string(), "sys-cc".to_string()),
                ("format.headers".to_string(), "X-Glb: 1".to_string()),
                ("format.to".to_string(), "glb-to".to_string()),
                ("format.to".to_string(), "T1 <t1@example.com>".to_string()),
                (
                    "format.headers".to_string(),
                    "To: H <h@example.com>".to_string()
                ),
                ("format.to".to_string(), "T2 <t2@example.com>".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn cascaded_entries_strict_reports_read_failure() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("create tempdir");
        let glb_dir = tmp.path().join("global-is-a-dir");
        let loc_path = tmp.path().join("local.db");
        std::fs::create_dir_all(&glb_dir).expect("mkdir global dir");

        let loc_db = create_database(loc_path.to_str().expect("loc utf8"))
            .await
            .expect("create loc db");
        ConfigKv::add_with_conn(&loc_db, "format.to", "l1", false)
            .await
            .expect("add l1");
        loc_db.close().await.expect("close loc db");

        let err = read_cascaded_config_entries_strict_from_sources(
            LocalIdentityTarget::ExplicitDb(&loc_path),
            Some(&glb_dir),
            None,
            &["format.headers", "format.to", "format.cc"],
        )
        .await
        .expect_err("unreadable global db must return Err");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("format.to"),
            "error must name the unreadable config keys: {rendered}"
        );
    }

    #[tokio::test]
    async fn cascaded_values_fail_closed_orders_scopes_keys_and_matches_case_insensitively() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("create tempdir");
        let sys_path = tmp.path().join("system.db");
        let glb_path = tmp.path().join("global.db");
        let loc_path = tmp.path().join("local.db");

        let sys_db = crate::internal::db::schema::create_configuration_database(
            &sys_path,
            DatabaseRole::SystemConfig,
        )
        .await
        .expect("create sys config db");
        ConfigKv::add_with_conn(&sys_db, "TRANSFER.HIDEREFS", "refs/heads/sys1", false)
            .await
            .expect("add sys transfer");
        ConfigKv::add_with_conn(&sys_db, "Fetch.HideRefs", "!refs/heads/sys1", false)
            .await
            .expect("add sys fetch");
        sys_db.close().await.expect("close sys db");

        let glb_db = crate::internal::db::schema::create_configuration_database(
            &glb_path,
            DatabaseRole::GlobalConfig,
        )
        .await
        .expect("create glb config db");
        ConfigKv::add_with_conn(&glb_db, "transfer.hiderefs", "refs/heads/glb1", false)
            .await
            .expect("add glb transfer 1");
        ConfigKv::add_with_conn(&glb_db, "transfer.hideRefs", "refs/heads/glb2", false)
            .await
            .expect("add glb transfer 2");
        glb_db.close().await.expect("close glb db");

        let loc_db = create_database(loc_path.to_str().expect("loc utf8"))
            .await
            .expect("create loc db");
        ConfigKv::add_with_conn(&loc_db, "fetch.hideRefs", "!refs/heads/glb2", false)
            .await
            .expect("add loc fetch");
        ConfigKv::add_with_conn(&loc_db, "transfer.hideRefs", "refs/heads/loc1", false)
            .await
            .expect("add loc transfer");
        loc_db.close().await.expect("close loc db");

        let values = read_cascaded_config_values_fail_closed_from_sources(
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::ExplicitDb(&loc_path),
                global: Some(&glb_path),
                system: Some(&sys_path),
            },
            &["transfer.hideRefs", "fetch.hideRefs"],
        )
        .await
        .expect("fail-closed cascade should succeed");

        assert_eq!(
            values,
            vec![
                ("refs/heads/sys1".to_string(), FailClosedConfigScope::System),
                (
                    "!refs/heads/sys1".to_string(),
                    FailClosedConfigScope::System
                ),
                ("refs/heads/glb1".to_string(), FailClosedConfigScope::Global),
                ("refs/heads/glb2".to_string(), FailClosedConfigScope::Global),
                ("refs/heads/loc1".to_string(), FailClosedConfigScope::Local),
                ("!refs/heads/glb2".to_string(), FailClosedConfigScope::Local),
            ]
        );
    }

    #[tokio::test]
    async fn cascaded_values_fail_closed_rejects_unreadable_system_and_global_and_future_schema() {
        use sea_orm::{ConnectionTrait, Statement};

        let tmp = tempfile::tempdir().expect("create tempdir");
        let missing = tmp.path().join("missing.db");
        let garbage_sys = tmp.path().join("garbage-sys.db");
        let garbage_glb = tmp.path().join("garbage-glb.db");
        let future_glb = tmp.path().join("future-glb.db");
        std::fs::write(&garbage_sys, "garbage").expect("write garbage sys");
        std::fs::write(&garbage_glb, "garbage").expect("write garbage glb");

        // Missing files produce empty list (no error).
        let empty = read_cascaded_config_values_fail_closed_from_sources(
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::None,
                global: Some(&missing),
                system: Some(&missing),
            },
            &["transfer.hideRefs", "fetch.hideRefs"],
        )
        .await
        .expect("missing DBs should be empty");
        assert!(empty.is_empty());

        // Unreadable system DB fails closed with System scope.
        let sys_err = read_cascaded_config_values_fail_closed_from_sources(
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::None,
                global: Some(&missing),
                system: Some(&garbage_sys),
            },
            &["transfer.hideRefs", "fetch.hideRefs"],
        )
        .await
        .expect_err("unreadable system DB must fail closed");
        assert_eq!(sys_err.scope, FailClosedConfigScope::System);

        // Unreadable global DB fails closed with Global scope.
        let glb_err = read_cascaded_config_values_fail_closed_from_sources(
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::None,
                global: Some(&garbage_glb),
                system: Some(&missing),
            },
            &["transfer.hideRefs", "fetch.hideRefs"],
        )
        .await
        .expect_err("unreadable global DB must fail closed");
        assert_eq!(glb_err.scope, FailClosedConfigScope::Global);

        // Newer-schema global DB fails closed with Global scope.
        let glb_db = crate::internal::db::schema::create_configuration_database(
            &future_glb,
            DatabaseRole::GlobalConfig,
        )
        .await
        .expect("create future glb config db");
        glb_db
            .execute_raw(Statement::from_string(
                glb_db.get_database_backend(),
                "CREATE TABLE IF NOT EXISTS schema_versions (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL)".to_string(),
            ))
            .await
            .expect("ensure schema_versions table");
        glb_db
            .execute_raw(Statement::from_string(
                glb_db.get_database_backend(),
                "INSERT INTO schema_versions (version, name, applied_at) VALUES (2099010101, 'future-reader', '2000-01-01T00:00:00Z')".to_string(),
            ))
            .await
            .expect("insert future schema row");
        glb_db.close().await.expect("close future glb db");

        let future_err = read_cascaded_config_values_fail_closed_from_sources(
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::None,
                global: Some(&future_glb),
                system: Some(&missing),
            },
            &["transfer.hideRefs", "fetch.hideRefs"],
        )
        .await
        .expect_err("newer-schema global DB must fail closed");
        assert_eq!(future_err.scope, FailClosedConfigScope::Global);
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Issue #557 (CO-06 / CO-19 / CO-22..CO-26): CLI `-c` override parser tests
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn cfg06_first_equals() {
        let entry =
            ConfigOverrideEntry::parse("core.expr=a=b=c").expect("split on first '=' must succeed");
        assert_eq!(entry.raw_key, "core.expr");
        assert_eq!(entry.identity.section(), "core");
        assert_eq!(entry.identity.subsection(), None);
        assert_eq!(entry.identity.variable(), "expr");
        assert_eq!(entry.value, "a=b=c");
    }

    #[test]
    fn cfg06_empty() {
        let entry =
            ConfigOverrideEntry::parse("core.empty=").expect("empty value must be present-empty");
        assert_eq!(entry.raw_key, "core.empty");
        assert_eq!(entry.value, "");
        let snapshot = CliConfigOverrides::parse_all(["core.empty="]).expect("snapshot");
        let hit = snapshot
            .get_last("core.empty")
            .expect("present-empty must hit");
        assert_eq!(hit.value, "");
    }

    #[test]
    fn cfg19_last_wins() {
        let snapshot = CliConfigOverrides::parse_all([
            "core.sample=first",
            "core.sample=second",
            "core.sample=third",
        ])
        .expect("repeated overrides parse");
        assert_eq!(snapshot.len(), 3);
        assert_eq!(
            snapshot.get_last("core.sample").map(|e| e.value.as_str()),
            Some("third")
        );
    }

    #[test]
    fn cfg19_section_case() {
        let snapshot = CliConfigOverrides::parse_all(["Core.sample=first", "CORE.sample=second"])
            .expect("case-varying section overrides parse");
        assert_eq!(
            snapshot.get_last("core.sample").map(|e| e.value.as_str()),
            Some("second")
        );
        assert_eq!(
            snapshot.get_last("cOrE.sample").map(|e| e.value.as_str()),
            Some("second")
        );
    }

    #[test]
    fn cfg19_variable_case() {
        let snapshot = CliConfigOverrides::parse_all(["core.fileMode=true", "core.FILEMODE=false"])
            .expect("case-varying variable overrides parse");
        assert_eq!(
            snapshot.get_last("core.filemode").map(|e| e.value.as_str()),
            Some("false")
        );
        assert_eq!(
            snapshot.get_last("core.fileMode").map(|e| e.value.as_str()),
            Some("false")
        );
    }

    #[test]
    fn cfg19_subsection_case() {
        let snapshot = CliConfigOverrides::parse_all([
            "remote.Origin.url=https://upper.example/repo",
            "remote.origin.url=https://lower.example/repo",
        ])
        .expect("case-sensitive subsections parse");
        assert_eq!(
            snapshot
                .get_last("remote.Origin.url")
                .map(|e| e.value.as_str()),
            Some("https://upper.example/repo")
        );
        assert_eq!(
            snapshot
                .get_last("remote.origin.url")
                .map(|e| e.value.as_str()),
            Some("https://lower.example/repo")
        );
        assert!(snapshot.get_last("remote.ORIGIN.url").is_none());
    }

    #[test]
    fn cfg19_dotted_subsection() {
        let snapshot = CliConfigOverrides::parse_all(["Branch.feature.v1.2.Remote=upstream"])
            .expect("dotted subsection parses");
        let hit = snapshot
            .get_last("branch.feature.v1.2.remote")
            .expect("dotted subsection matches");
        assert_eq!(hit.identity.section(), "branch");
        assert_eq!(hit.identity.subsection(), Some("feature.v1.2"));
        assert_eq!(hit.identity.variable(), "remote");
        assert_eq!(hit.value, "upstream");
    }

    #[test]
    fn cfg22_empty() {
        assert_eq!(
            ConfigOverrideEntry::parse(".var=1"),
            Err(ConfigOverrideParseError::EmptySection)
        );
    }

    #[test]
    fn cfg22_upper() {
        let entry = ConfigOverrideEntry::parse("Core.var=1").expect("uppercase section start");
        assert_eq!(entry.identity.section(), "core");
    }

    #[test]
    fn cfg22_lower() {
        let entry = ConfigOverrideEntry::parse("core.var=1").expect("lowercase section start");
        assert_eq!(entry.identity.section(), "core");
    }

    #[test]
    fn cfg22_digit() {
        assert_eq!(
            ConfigOverrideEntry::parse("1core.var=1"),
            Err(ConfigOverrideParseError::InvalidSectionStart)
        );
    }

    #[test]
    fn cfg22_hyphen() {
        assert_eq!(
            ConfigOverrideEntry::parse("-core.var=1"),
            Err(ConfigOverrideParseError::InvalidSectionStart)
        );
    }

    #[test]
    fn cfg22_punctuation() {
        for raw in ["_core.var=1", "@core.var=1", "!core.var=1", "/core.var=1"] {
            assert_eq!(
                ConfigOverrideEntry::parse(raw),
                Err(ConfigOverrideParseError::InvalidSectionStart),
                "raw={raw}"
            );
        }
    }

    #[test]
    fn cfg22_control() {
        for raw in [
            " core.var=1",
            "\tcore.var=1",
            "\ncore.var=1",
            "\0core.var=1",
        ] {
            assert_eq!(
                ConfigOverrideEntry::parse(raw),
                Err(ConfigOverrideParseError::InvalidSectionStart),
                "raw={raw:?}"
            );
        }
    }

    #[test]
    fn cfg22_non_ascii() {
        for raw in ["écore.var=1", "中core.var=1", "αcore.var=1"] {
            assert_eq!(
                ConfigOverrideEntry::parse(raw),
                Err(ConfigOverrideParseError::InvalidSectionStart),
                "raw={raw}"
            );
        }
    }

    #[test]
    fn cfg23_empty() {
        assert_eq!(
            ConfigOverrideEntry::parse("core.=1"),
            Err(ConfigOverrideParseError::EmptyVariable)
        );
        assert_eq!(
            ConfigOverrideEntry::parse("core.sub.=1"),
            Err(ConfigOverrideParseError::EmptyVariable)
        );
    }

    #[test]
    fn cfg23_upper() {
        let entry = ConfigOverrideEntry::parse("core.Var=1").expect("uppercase variable start");
        assert_eq!(entry.identity.variable(), "var");
    }

    #[test]
    fn cfg23_lower() {
        let entry = ConfigOverrideEntry::parse("core.var=1").expect("lowercase variable start");
        assert_eq!(entry.identity.variable(), "var");
    }

    #[test]
    fn cfg23_digit() {
        assert_eq!(
            ConfigOverrideEntry::parse("core.1var=1"),
            Err(ConfigOverrideParseError::InvalidVariableStart)
        );
    }

    #[test]
    fn cfg23_hyphen() {
        assert_eq!(
            ConfigOverrideEntry::parse("core.-var=1"),
            Err(ConfigOverrideParseError::InvalidVariableStart)
        );
    }

    #[test]
    fn cfg23_punctuation() {
        for raw in ["core._var=1", "core.@var=1", "core.!var=1", "core./var=1"] {
            assert_eq!(
                ConfigOverrideEntry::parse(raw),
                Err(ConfigOverrideParseError::InvalidVariableStart),
                "raw={raw}"
            );
        }
    }

    #[test]
    fn cfg23_control() {
        for raw in [
            "core. var=1",
            "core.\tvar=1",
            "core.\nvar=1",
            "core.\0var=1",
        ] {
            assert_eq!(
                ConfigOverrideEntry::parse(raw),
                Err(ConfigOverrideParseError::InvalidVariableStart),
                "raw={raw:?}"
            );
        }
    }

    #[test]
    fn cfg23_non_ascii() {
        for raw in ["core.évar=1", "core.中var=1", "core.αvar=1"] {
            assert_eq!(
                ConfigOverrideEntry::parse(raw),
                Err(ConfigOverrideParseError::InvalidVariableStart),
                "raw={raw}"
            );
        }
    }

    #[test]
    fn cfg24_upper() {
        let entry = ConfigOverrideEntry::parse("aB.var=1").expect("uppercase section tail");
        assert_eq!(entry.identity.section(), "ab");
    }

    #[test]
    fn cfg24_lower() {
        let entry = ConfigOverrideEntry::parse("ab.var=1").expect("lowercase section tail");
        assert_eq!(entry.identity.section(), "ab");
    }

    #[test]
    fn cfg24_digit() {
        let entry = ConfigOverrideEntry::parse("a1.var=1").expect("digit section tail");
        assert_eq!(entry.identity.section(), "a1");
    }

    #[test]
    fn cfg24_hyphen() {
        let entry = ConfigOverrideEntry::parse("a-b.var=1").expect("hyphen section tail");
        assert_eq!(entry.identity.section(), "a-b");
    }

    #[test]
    fn cfg24_underscore() {
        assert_eq!(
            ConfigOverrideEntry::parse("a_b.var=1"),
            Err(ConfigOverrideParseError::InvalidSectionChar)
        );
    }

    #[test]
    fn cfg24_punctuation() {
        for raw in ["a/b.var=1", "a@b.var=1", "a:b.var=1", "a+b.var=1"] {
            assert_eq!(
                ConfigOverrideEntry::parse(raw),
                Err(ConfigOverrideParseError::InvalidSectionChar),
                "raw={raw}"
            );
        }
    }

    #[test]
    fn cfg24_control() {
        for raw in ["a b.var=1", "a\tb.var=1", "a\nb.var=1", "a\0b.var=1"] {
            assert_eq!(
                ConfigOverrideEntry::parse(raw),
                Err(ConfigOverrideParseError::InvalidSectionChar),
                "raw={raw:?}"
            );
        }
    }

    #[test]
    fn cfg24_non_ascii() {
        for raw in ["aéb.var=1", "a中b.var=1", "aαb.var=1"] {
            assert_eq!(
                ConfigOverrideEntry::parse(raw),
                Err(ConfigOverrideParseError::InvalidSectionChar),
                "raw={raw}"
            );
        }
    }

    #[test]
    fn cfg25_upper() {
        let entry = ConfigOverrideEntry::parse("core.aB=1").expect("uppercase variable tail");
        assert_eq!(entry.identity.variable(), "ab");
    }

    #[test]
    fn cfg25_lower() {
        let entry = ConfigOverrideEntry::parse("core.ab=1").expect("lowercase variable tail");
        assert_eq!(entry.identity.variable(), "ab");
    }

    #[test]
    fn cfg25_digit() {
        let entry = ConfigOverrideEntry::parse("core.a1=1").expect("digit variable tail");
        assert_eq!(entry.identity.variable(), "a1");
    }

    #[test]
    fn cfg25_hyphen() {
        let entry = ConfigOverrideEntry::parse("core.a-b=1").expect("hyphen variable tail");
        assert_eq!(entry.identity.variable(), "a-b");
    }

    #[test]
    fn cfg25_underscore() {
        assert_eq!(
            ConfigOverrideEntry::parse("core.a_b=1"),
            Err(ConfigOverrideParseError::InvalidVariableChar)
        );
    }

    #[test]
    fn cfg25_punctuation() {
        for raw in ["core.a/b=1", "core.a@b=1", "core.a:b=1", "core.a+b=1"] {
            assert_eq!(
                ConfigOverrideEntry::parse(raw),
                Err(ConfigOverrideParseError::InvalidVariableChar),
                "raw={raw}"
            );
        }
    }

    #[test]
    fn cfg25_control() {
        for raw in ["core.a b=1", "core.a\tb=1", "core.a\nb=1", "core.a\0b=1"] {
            assert_eq!(
                ConfigOverrideEntry::parse(raw),
                Err(ConfigOverrideParseError::InvalidVariableChar),
                "raw={raw:?}"
            );
        }
    }

    #[test]
    fn cfg25_non_ascii() {
        for raw in ["core.aéb=1", "core.a中b=1", "core.aαb=1"] {
            assert_eq!(
                ConfigOverrideEntry::parse(raw),
                Err(ConfigOverrideParseError::InvalidVariableChar),
                "raw={raw}"
            );
        }
    }

    #[test]
    fn cfg26_absent() {
        let entry = ConfigOverrideEntry::parse("core.bare=true").expect("two-segment key");
        assert_eq!(entry.identity.section(), "core");
        assert_eq!(entry.identity.subsection(), None);
        assert_eq!(entry.identity.variable(), "bare");
        assert_eq!(entry.value, "true");
    }

    #[test]
    fn cfg26_empty() {
        assert_eq!(
            ConfigOverrideEntry::parse("core..bare=true"),
            Err(ConfigOverrideParseError::EmptySubsection)
        );
    }

    #[test]
    fn cfg26_control() {
        for raw in [
            "remote.bad\nname.url=x",
            "remote.bad\rname.url=x",
            "remote.bad\tname.url=x",
            "remote.bad\0name.url=x",
            "remote.bad\x7fname.url=x",
        ] {
            assert_eq!(
                ConfigOverrideEntry::parse(raw),
                Err(ConfigOverrideParseError::InvalidSubsectionControlChar),
                "raw={raw:?}"
            );
        }
    }

    #[test]
    fn cfg26_non_ascii() {
        let entry = ConfigOverrideEntry::parse("remote.日本語-É.url=https://example.com")
            .expect("non-ASCII subsection preserved");
        assert_eq!(entry.identity.section(), "remote");
        assert_eq!(entry.identity.subsection(), Some("日本語-É"));
        assert_eq!(entry.identity.variable(), "url");
        assert_eq!(entry.value, "https://example.com");
    }

    #[test]
    fn cfg26_dotted() {
        let entry =
            ConfigOverrideEntry::parse("url.https://git.example.com.insteadOf=git://example.com")
                .expect("dotted subsection keeps all segments");
        assert_eq!(entry.identity.section(), "url");
        assert_eq!(entry.identity.subsection(), Some("https://git.example.com"));
        assert_eq!(entry.identity.variable(), "insteadof");
        assert_eq!(entry.value, "git://example.com");
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Issue #557 (CO-13 / CO-14 / CO-27 / CO-28 / CO-02): Protected keys,
    // task-local override scope, and cascade reader integration tests
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn cfg27_protected_keys_rejected_before_syntax_and_redacted() {
        const CANARY: &str = "SECRET_CANARY_9f3c7a";
        let protected_keys = [
            "vault.env.foo",
            "vault.env.GEMINI_API_KEY",
            "VAULT.ENV.UPPER_KEY",
            "vault.unsealkey",
            "Vault.UnsealKey",
            "vault.roottoken",
            "vault.roottoken_enc",
            "VAULT.ROOTTOKEN_ENC",
            "vault.roottoken.extra",
            "vault.gpg.seckey_enc",
            "Vault.Gpg.Seckey_Enc",
            "vault.ssh.origin.privkey",
            "custom.MySub.PRIVKEY",
            "auth.token.example",
            "Auth.Token.github.com",
            "core.askpass",
            "core.askPass",
            "CORE.ASKPASS",
            "core.objectformat",
            "Core.ObjectFormat",
            "upgrade.mode",
            "UPGRADE.channel",
            "user.secret",
            "user.secretkey",
            "user.token",
            "user.password",
            "user.credential",
            "user.privatekey",
            "user.accesskey",
            "user.apikey",
            "user.api_key",
            "vault.env.publickey",
            "auth.token.publickey",
        ];

        for key in protected_keys {
            let raw = format!("{key}={CANARY}");
            let err = ConfigOverrideEntry::parse(&raw)
                .expect_err(&format!("{key} must be rejected as protected"));
            assert_eq!(
                err,
                ConfigOverrideParseError::ProtectedKey {
                    key: key.to_string(),
                },
                "expected ProtectedKey for {key} (before syntax validation)"
            );
            let rendered = err.to_string();
            assert!(
                !rendered.contains(CANARY),
                "ProtectedKey Display must NEVER echo value for {key}: {rendered}"
            );
            assert!(
                rendered.contains(key),
                "ProtectedKey Display should name key {key}: {rendered}"
            );
        }
    }

    #[test]
    fn cfg28_public_key_exemption() {
        for (raw, expected_section, expected_sub, expected_var, expected_val) in [
            (
                "user.publickey=ssh-ed25519 AAAA",
                "user",
                None,
                "publickey",
                "ssh-ed25519 AAAA",
            ),
            (
                "vault.ssh.origin.pubkey=ssh-ed25519 BBBB",
                "vault",
                Some("ssh.origin"),
                "pubkey",
                "ssh-ed25519 BBBB",
            ),
            (
                "vault.gpg.pubkey=armored-public",
                "vault",
                Some("gpg"),
                "pubkey",
                "armored-public",
            ),
            ("user.my-public-key=ok", "user", None, "my-public-key", "ok"),
        ] {
            let entry = ConfigOverrideEntry::parse(raw)
                .unwrap_or_else(|err| panic!("public key exemption must allow {raw}: {err}"));
            assert_eq!(entry.identity.section(), expected_section);
            assert_eq!(entry.identity.subsection(), expected_sub);
            assert_eq!(entry.identity.variable(), expected_var);
            assert_eq!(entry.value, expected_val);
        }
    }

    #[tokio::test]
    async fn cfg13_concurrent_requests() {
        assert!(current_cli_config_overrides().is_none());

        let barrier = Arc::new(tokio::sync::Barrier::new(3));

        let ov_a = Arc::new(
            CliConfigOverrides::parse_all(["user.name=Alice", "core.task=one"]).expect("parse a"),
        );
        let ov_b = Arc::new(
            CliConfigOverrides::parse_all(["user.name=Bob", "core.task=two"]).expect("parse b"),
        );

        let b1 = Arc::clone(&barrier);
        let task_a = tokio::spawn(with_cli_config_overrides(ov_a, async move {
            b1.wait().await;
            let got = current_cli_config_override_last("user.name").map(|e| e.value);
            let nested_unbound = tokio::spawn(async { current_cli_config_overrides().is_none() })
                .await
                .expect("nested unbound join");
            b1.wait().await;
            let after = current_cli_config_override_last("core.task").map(|e| e.value);
            (got, nested_unbound, after)
        }));

        let b2 = Arc::clone(&barrier);
        let task_b = tokio::spawn(with_cli_config_overrides(ov_b, async move {
            b2.wait().await;
            let got = current_cli_config_override_last("user.name").map(|e| e.value);
            b2.wait().await;
            let after = current_cli_config_override_last("core.task").map(|e| e.value);
            (got, after)
        }));

        let b3 = Arc::clone(&barrier);
        let task_unbound = tokio::spawn(async move {
            b3.wait().await;
            let got = current_cli_config_overrides();
            b3.wait().await;
            got
        });

        let (a_name, nested_unbound, a_task) = task_a.await.expect("task_a join");
        let (b_name, b_task) = task_b.await.expect("task_b join");
        let unbound_got = task_unbound.await.expect("task_unbound join");

        assert_eq!(a_name.as_deref(), Some("Alice"));
        assert!(
            nested_unbound,
            "spawned task must NOT inherit task-local overrides implicitly"
        );
        assert_eq!(a_task.as_deref(), Some("one"));
        assert_eq!(b_name.as_deref(), Some("Bob"));
        assert_eq!(b_task.as_deref(), Some("two"));
        assert!(unbound_got.is_none());
        assert!(current_cli_config_overrides().is_none());
    }

    #[tokio::test]
    async fn cfg13_scope_revoked_on_return_panic_and_cancel() {
        let ov = Arc::new(CliConfigOverrides::parse_all(["core.revoked=yes"]).expect("parse"));

        // 1. Return revocation.
        let inside = with_cli_config_overrides(Arc::clone(&ov), async {
            current_cli_config_override_last("core.revoked").map(|e| e.value)
        })
        .await;
        assert_eq!(inside.as_deref(), Some("yes"));
        assert!(current_cli_config_overrides().is_none());

        // 2. Panic revocation.
        let panic_handle = tokio::spawn(with_cli_config_overrides(Arc::clone(&ov), async {
            assert_eq!(
                current_cli_config_override_last("core.revoked")
                    .map(|e| e.value)
                    .as_deref(),
                Some("yes")
            );
            panic!("intentional panic inside override scope");
        }));
        let join_err = panic_handle
            .await
            .expect_err("panicking task must fail join");
        assert!(join_err.is_panic());
        assert!(current_cli_config_overrides().is_none());

        // 3. Cancellation revocation.
        let (tx, rx) = tokio::sync::oneshot::channel();
        let cancel_handle = tokio::spawn(with_cli_config_overrides(ov, async move {
            let val = current_cli_config_override_last("core.revoked").map(|e| e.value);
            let _ = tx.send(val);
            std::future::pending::<()>().await;
        }));
        let observed = rx.await.expect("task reached pending point");
        assert_eq!(observed.as_deref(), Some("yes"));
        cancel_handle.abort();
        let cancel_err = cancel_handle.await.expect_err("aborted task must cancel");
        assert!(cancel_err.is_cancelled());
        assert!(current_cli_config_overrides().is_none());
    }

    #[tokio::test]
    async fn cfg02_precedence_empty_no_decrypt_and_miss() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "custom.scfx1branch", "persisted-main", false)
            .await
            .expect("set branch");
        ConfigKv::set_with_conn(&loc_db, "custom.scfx1empty", "persisted-nonempty", false)
            .await
            .expect("set empty");
        // Undecryptable ciphertext with encrypted=true and no vault present.
        ConfigKv::set_with_conn(&loc_db, "custom.scfx1enc", "deadbeef", true)
            .await
            .expect("set encrypted");
        ConfigKv::set_with_conn(&loc_db, "custom.scfx1other", "persisted-other", false)
            .await
            .expect("set other");
        loc_db.close().await.expect("close local db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);

        // Baseline without override: persisted values win, and encrypted key fails decryption.
        assert_eq!(
            read_cascaded_config_value_strict(target, "custom.scfx1branch")
                .await
                .expect("baseline branch")
                .as_deref(),
            Some("persisted-main")
        );
        assert!(
            read_cascaded_config_value_strict(target, "custom.scfx1enc")
                .await
                .is_err(),
            "unshadowed encrypted row without vault must fail decryption"
        );

        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "custom.scfx1branch=first",
                "CUSTOM.SCFX1BRANCH=trunk",
                "custom.scfx1empty=",
                "custom.scfx1enc=plain-override",
            ])
            .expect("parse overrides"),
        );

        with_cli_config_overrides(overrides, async {
            // Precedence + case-insensitive last-wins.
            assert_eq!(
                read_cascaded_config_value_strict(target, "custom.scfx1branch")
                    .await
                    .expect("override branch")
                    .as_deref(),
                Some("trunk")
            );
            // Present-empty must NOT fall back to persisted scope.
            assert_eq!(
                read_cascaded_config_value_strict(target, "custom.scfx1empty")
                    .await
                    .expect("present-empty override")
                    .as_deref(),
                Some("")
            );
            // Shadowed persisted encrypted value must NOT be decrypted.
            assert_eq!(
                read_cascaded_config_value_strict(target, "custom.scfx1enc")
                    .await
                    .expect("shadowed encrypted override must not decrypt")
                    .as_deref(),
                Some("plain-override")
            );
            // Miss delegates verbatim to persisted cascade.
            assert_eq!(
                read_cascaded_config_value_strict(target, "custom.scfx1other")
                    .await
                    .expect("unshadowed key")
                    .as_deref(),
                Some("persisted-other")
            );
        })
        .await;
    }

    #[tokio::test]
    async fn cfg13_direct_reader() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "custom.direct13", "persisted-value", false)
            .await
            .expect("set persisted");
        loc_db.close().await.expect("close db");

        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let overrides = Arc::new(
            CliConfigOverrides::parse_all(["custom.direct13=cli-only-value"]).expect("parse"),
        );

        let b_scoped = Arc::clone(&barrier);
        let scoped_task = tokio::spawn(with_cli_config_overrides(overrides, async move {
            let inside = current_cli_config_override_last("custom.direct13").map(|e| e.value);
            b_scoped.wait().await;
            b_scoped.wait().await;
            inside
        }));

        barrier.wait().await;
        // Unbound direct async reader must NOT see the concurrent task's CLI override.
        assert!(current_cli_config_overrides().is_none());
        assert!(current_cli_config_override_last("custom.direct13").is_none());
        let direct_strict = read_cascaded_config_value_strict(
            LocalIdentityTarget::ExplicitDb(&loc_path),
            "custom.direct13",
        )
        .await
        .expect("direct strict read");
        assert_eq!(direct_strict.as_deref(), Some("persisted-value"));

        // Unbound direct std::thread reader must also see no CLI override.
        let thread_saw_none = std::thread::spawn(|| current_cli_config_overrides().is_none())
            .join()
            .expect("direct thread join");
        assert!(thread_saw_none);

        barrier.wait().await;
        let inside = scoped_task.await.expect("scoped task join");
        assert_eq!(inside.as_deref(), Some("cli-only-value"));
    }

    #[tokio::test]
    async fn cfg20_tokio_rebind() {
        let overrides =
            Arc::new(CliConfigOverrides::parse_all(["custom.tokio20=from-tokio"]).expect("parse"));
        let (worker_ready_tx, worker_ready_rx) = tokio::sync::oneshot::channel();
        let (worker_handle_tx, worker_handle_rx) = tokio::sync::oneshot::channel();

        with_cli_config_overrides(overrides, async move {
            let worker = spawn_with_cli_config_override_lease(async move {
                let lease = capture_cli_config_override_lease().expect("rebound lease");
                let before = current_cli_config_override_last("custom.tokio20").map(|e| e.value);
                let _ = worker_ready_tx.send(());
                lease.revoked().await;
                let after = current_cli_config_override_last("custom.tokio20").map(|e| e.value);
                (before, after, lease.is_revoked())
            });
            worker_ready_rx.await.expect("worker observed active lease");
            let _ = worker_handle_tx.send(worker);
        })
        .await;

        let worker = worker_handle_rx.await.expect("worker handle");
        let (before, after, revoked) =
            tokio::time::timeout(std::time::Duration::from_secs(5), worker)
                .await
                .expect("bounded worker join")
                .expect("worker did not panic");
        assert_eq!(before.as_deref(), Some("from-tokio"));
        assert!(revoked, "lease must be revoked once parent invocation ends");
        assert_eq!(
            after, None,
            "rebound tokio worker must not read overrides after revocation"
        );
    }

    #[tokio::test]
    async fn cfg20_blocking_rebind() {
        let overrides = Arc::new(
            CliConfigOverrides::parse_all(["custom.blocking20=from-blocking"]).expect("parse"),
        );
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (handle_tx, handle_rx) = tokio::sync::oneshot::channel();

        with_cli_config_overrides(overrides, async move {
            let handle = spawn_blocking_with_cli_config_override_lease(move || {
                let lease = capture_cli_config_override_lease().expect("blocking lease");
                let before = current_cli_config_override_last("custom.blocking20").map(|e| e.value);
                let _ = ready_tx.send(());
                done_rx.recv().expect("parent dropped scope");
                let after = current_cli_config_override_last("custom.blocking20").map(|e| e.value);
                (before, after, lease.is_revoked())
            });
            ready_rx.recv().expect("blocking worker read before drop");
            let _ = handle_tx.send(handle);
        })
        .await;

        let worker = handle_rx.await.expect("blocking handle");
        let _ = done_tx.send(());
        let (before, after, revoked) =
            tokio::time::timeout(std::time::Duration::from_secs(5), worker)
                .await
                .expect("bounded blocking join")
                .expect("blocking worker did not panic");
        assert_eq!(before.as_deref(), Some("from-blocking"));
        assert!(revoked);
        assert_eq!(after, None);
    }

    #[tokio::test]
    async fn cfg20_thread_rebind() {
        let overrides = Arc::new(
            CliConfigOverrides::parse_all(["custom.thread20=from-std-thread"]).expect("parse"),
        );
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        let thread_handle = with_cli_config_overrides(overrides, async move {
            let handle = spawn_thread_with_cli_config_override_lease(move || {
                let lease = capture_cli_config_override_lease().expect("thread lease");
                let before = current_cli_config_override_last("custom.thread20").map(|e| e.value);
                let _ = ready_tx.send(());
                done_rx.recv().expect("parent dropped scope");
                let after = current_cli_config_override_last("custom.thread20").map(|e| e.value);
                (before, after, lease.is_revoked())
            });
            ready_rx.recv().expect("std::thread read before drop");
            handle
        })
        .await;

        let _ = done_tx.send(());
        let (before, after, revoked) = thread_handle.join().expect("std::thread join");
        assert_eq!(before.as_deref(), Some("from-std-thread"));
        assert!(revoked);
        assert_eq!(after, None);
    }

    #[tokio::test]
    async fn cfg20_unbound_worker() {
        let overrides = Arc::new(
            CliConfigOverrides::parse_all(["custom.unbound20=never-inherit"]).expect("parse"),
        );
        with_cli_config_overrides(overrides, async {
            assert_eq!(
                current_cli_config_override_last("custom.unbound20")
                    .map(|e| e.value)
                    .as_deref(),
                Some("never-inherit")
            );
            let unbound_tokio = tokio::spawn(async {
                (
                    current_cli_config_overrides().is_none(),
                    capture_cli_config_override_lease().is_none(),
                )
            })
            .await
            .expect("unbound tokio join");
            assert_eq!(unbound_tokio, (true, true));

            let unbound_blocking = tokio::task::spawn_blocking(|| {
                (
                    current_cli_config_overrides().is_none(),
                    capture_cli_config_override_lease().is_none(),
                )
            })
            .await
            .expect("unbound blocking join");
            assert_eq!(unbound_blocking, (true, true));

            let unbound_thread = std::thread::spawn(|| {
                (
                    current_cli_config_overrides().is_none(),
                    capture_cli_config_override_lease().is_none(),
                )
            })
            .join()
            .expect("unbound thread join");
            assert_eq!(unbound_thread, (true, true));
        })
        .await;
    }

    #[tokio::test]
    async fn cfg02_precedence() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "custom.cfg02prec", "persisted-local", false)
            .await
            .expect("set persisted");
        loc_db.close().await.expect("close db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        assert_eq!(
            read_cascaded_config_value_strict(target, "custom.cfg02prec")
                .await
                .expect("baseline")
                .as_deref(),
            Some("persisted-local")
        );

        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "custom.cfg02prec=first-cli",
                "CUSTOM.CFG02PREC=last-cli",
            ])
            .expect("parse"),
        );
        with_cli_config_overrides(overrides, async {
            assert_eq!(
                read_cascaded_config_value_strict(target, "custom.cfg02prec")
                    .await
                    .expect("override precedence")
                    .as_deref(),
                Some("last-cli")
            );
        })
        .await;
    }

    #[tokio::test]
    async fn cfg02_empty() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "custom.cfg02empty", "persisted-nonempty", false)
            .await
            .expect("set persisted");
        loc_db.close().await.expect("close db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        let overrides =
            Arc::new(CliConfigOverrides::parse_all(["custom.cfg02empty="]).expect("parse"));
        with_cli_config_overrides(overrides, async {
            assert_eq!(
                read_cascaded_config_value_strict(target, "custom.cfg02empty")
                    .await
                    .expect("present-empty override must not fall back")
                    .as_deref(),
                Some("")
            );
        })
        .await;
    }

    #[tokio::test]
    async fn cfg02_no_decrypt() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        // Undecryptable ciphertext with encrypted=true and no vault.
        ConfigKv::set_with_conn(&loc_db, "custom.cfg02enc", "deadbeef", true)
            .await
            .expect("set encrypted");
        loc_db.close().await.expect("close db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        assert!(
            read_cascaded_config_value_strict(target, "custom.cfg02enc")
                .await
                .is_err(),
            "baseline without override must attempt decryption and fail"
        );

        let overrides = Arc::new(
            CliConfigOverrides::parse_all(["custom.cfg02enc=plain-override"]).expect("parse"),
        );
        with_cli_config_overrides(overrides, async {
            assert_eq!(
                read_cascaded_config_value_strict(target, "custom.cfg02enc")
                    .await
                    .expect("override must shadow persisted ciphertext without decrypting")
                    .as_deref(),
                Some("plain-override")
            );
        })
        .await;
    }

    #[tokio::test]
    async fn cfg02_miss() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "custom.cfg02persisted", "from-local-db", false)
            .await
            .expect("set persisted");
        loc_db.close().await.expect("close db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        let baseline_hit = read_cascaded_config_value_strict(target, "custom.cfg02persisted")
            .await
            .expect("baseline hit");
        let baseline_absent = read_cascaded_config_value_strict(target, "custom.cfg02absent")
            .await
            .expect("baseline absent");

        let overrides =
            Arc::new(CliConfigOverrides::parse_all(["custom.unrelated=override"]).expect("parse"));
        with_cli_config_overrides(overrides, async {
            assert_eq!(
                read_cascaded_config_value_strict(target, "custom.cfg02persisted")
                    .await
                    .expect("miss delegates hit verbatim"),
                baseline_hit
            );
            assert_eq!(
                read_cascaded_config_value_strict(target, "custom.cfg02absent")
                    .await
                    .expect("miss delegates absent verbatim"),
                baseline_absent
            );
        })
        .await;
    }

    #[tokio::test]
    async fn cfg02_multivalue_cascaded_appends_cli_in_argv_order() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::add_with_conn(&loc_db, "custom.scfx1multi", "l1", false)
            .await
            .expect("add l1");
        ConfigKv::add_with_conn(&loc_db, "custom.scfx1multi", "l2", false)
            .await
            .expect("add l2");
        loc_db.close().await.expect("close local db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "custom.scfx1multi=c1",
                "custom.scfx1other=o1",
                "CUSTOM.SCFX1MULTI=c2",
            ])
            .expect("parse overrides"),
        );

        with_cli_config_overrides(overrides, async {
            let values = read_cascaded_config_values_strict(target, "custom.scfx1multi")
                .await
                .expect("read multi values");
            assert_eq!(values, vec!["l1", "l2", "c1", "c2"]);

            let entries = read_cascaded_config_entries_strict_from_sources(
                target,
                None,
                None,
                &["custom.scfx1multi", "custom.scfx1other"],
            )
            .await
            .expect("read multi entries");
            assert_eq!(
                entries,
                vec![
                    ("custom.scfx1multi".to_string(), "l1".to_string()),
                    ("custom.scfx1multi".to_string(), "l2".to_string()),
                    ("custom.scfx1multi".to_string(), "c1".to_string()),
                    ("custom.scfx1other".to_string(), "o1".to_string()),
                    ("custom.scfx1multi".to_string(), "c2".to_string()),
                ]
            );
        })
        .await;
    }

    #[tokio::test]
    async fn cfg10_non_strict_decrypted_prefix_and_subsection_shadow() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "custom.scfx1nonstrict", "persisted-ns", false)
            .await
            .expect("set nonstrict");
        ConfigKv::set_with_conn(&loc_db, "custom.scfx1blank", "persisted-blank", false)
            .await
            .expect("set blank");
        ConfigKv::set_with_conn(&loc_db, "custom.scfx1dec", "deadbeef", true)
            .await
            .expect("set encrypted dec");
        ConfigKv::set_with_conn(&loc_db, "merge.scfx1broken.driver", "deadbeef", true)
            .await
            .expect("set encrypted subsection");
        ConfigKv::set_with_conn(&loc_db, "merge.scfx1plain.driver", "plain-cmd", false)
            .await
            .expect("set plain subsection");
        loc_db.close().await.expect("close local db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "custom.scfx1nonstrict=  override-ns  ",
                "custom.scfx1blank=   ",
                "custom.scfx1dec=override-dec",
                "Merge.scfx1broken.Driver=override-cmd",
                "merge.Scfx1Case.driver=upper-cmd",
                "merge.scfx1case.driver=lower-cmd",
                "mergetool.scfx1tool.cmd=tool-cmd",
            ])
            .expect("parse overrides"),
        );

        with_cli_config_overrides(overrides, async {
            assert_eq!(
                read_cascaded_config_value(target, "custom.scfx1nonstrict")
                    .await
                    .expect("non-strict hit")
                    .as_deref(),
                Some("override-ns")
            );
            // Non-strict whitespace-only falls back to persisted scope.
            assert_eq!(
                read_cascaded_config_value(target, "custom.scfx1blank")
                    .await
                    .expect("non-strict blank fallback")
                    .as_deref(),
                Some("persisted-blank")
            );
            // Decrypted non-empty override bypasses vault decryption.
            assert_eq!(
                read_cascaded_config_value_decrypted(target, "custom.scfx1dec")
                    .await
                    .expect("decrypted hit must not decrypt")
                    .as_deref(),
                Some("override-dec")
            );
            // Prefix aggregate includes matching CLI raw key.
            let prefix_keys =
                read_cascaded_config_keys_by_prefix_strict(target, "MERGETOOL.scfx1tool.")
                    .await
                    .expect("prefix aggregate");
            assert!(prefix_keys.contains("mergetool.scfx1tool.cmd"));
            // Subsection aggregate shadows encrypted row BEFORE decryption and preserves case.
            let drivers = read_cascaded_subsection_values_strict(target, "merge", "driver")
                .await
                .expect("subsection aggregate must skip shadowed encrypted row");
            assert_eq!(
                drivers.get("scfx1broken").map(String::as_str),
                Some("override-cmd")
            );
            assert_eq!(
                drivers.get("scfx1plain").map(String::as_str),
                Some("plain-cmd")
            );
            assert_eq!(
                drivers.get("Scfx1Case").map(String::as_str),
                Some("upper-cmd")
            );
            assert_eq!(
                drivers.get("scfx1case").map(String::as_str),
                Some("lower-cmd")
            );
        })
        .await;
    }

    #[test]
    fn cfg_matches_prefix_case_folding_and_subsections() {
        let remote_url = ConfigKeyIdentity::parse("REMOTE.temp.URL").expect("parse remote url");
        for matching in [
            "",
            "rem",
            "REM",
            "remote",
            "remote.",
            "REMOTE.",
            "remote.te",
            "remote.temp",
            "remote.temp.",
            "REMOTE.temp.",
            "remote.temp.u",
            "remote.temp.U",
            "remote.temp.url",
            "REMOTE.temp.URL",
        ] {
            assert!(
                remote_url.matches_prefix(matching),
                "expected {remote_url:?} to match prefix {matching:?}"
            );
        }
        for non_matching in [
            "remotex",
            "other.",
            "remote.Temp.",
            "remote.TEMP.",
            "remote.TE",
            "remote.temp2.",
            "remote.temp.urlx",
            "remote.temp.url.",
            "remote.temp..url",
        ] {
            assert!(
                !remote_url.matches_prefix(non_matching),
                "expected {remote_url:?} NOT to match prefix {non_matching:?}"
            );
        }

        let dotted_sub = ConfigKeyIdentity::parse("Remote.corp.Prod.URL").expect("parse dotted");
        assert!(dotted_sub.matches_prefix("remote.corp."));
        assert!(dotted_sub.matches_prefix("REMOTE.corp.Prod."));
        assert!(dotted_sub.matches_prefix("remote.corp.Prod.U"));
        assert!(!dotted_sub.matches_prefix("remote.Corp."));
        assert!(!dotted_sub.matches_prefix("remote.corp.prod."));

        let two_part = ConfigKeyIdentity::parse("Remote.pushDefault").expect("parse 2-part");
        assert!(two_part.matches_prefix("remote."));
        assert!(two_part.matches_prefix("REMOTE.PUSH"));
        assert!(two_part.matches_prefix("remote.pushdefault"));
        assert!(!two_part.matches_prefix("remote.pushdefault."));
        assert!(!two_part.matches_prefix("remote.temp."));

        let non_ascii =
            ConfigKeyIdentity::parse("Remote.日本語-É.Url").expect("parse non-ascii subsection");
        assert!(non_ascii.matches_prefix("remote.日本"));
        assert!(non_ascii.matches_prefix("REMOTE.日本語-É."));
        assert!(non_ascii.matches_prefix("remote.日本語-É.URL"));
        assert!(!non_ascii.matches_prefix("remote.日本語-é."));
    }

    #[tokio::test]
    async fn cfg_pooled_get_by_prefix_and_list_all_merge_cli_overrides_sqlite() {
        use crate::internal::{
            db::create_database,
            worktree_scope::{RequestScope, with_request_scope},
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_root = tmp.path().join("repo");
        let dot_libra = repo_root.join(".libra");
        std::fs::create_dir_all(&dot_libra).expect("mkdir .libra");
        let db_path = dot_libra.join(DATABASE);
        let db = create_database(db_path.to_str().expect("utf8"))
            .await
            .expect("create sqlite repo db");
        ConfigKv::set_with_conn(
            &db,
            "remote.origin.url",
            "https://persisted.invalid/origin.git",
            false,
        )
        .await
        .expect("seed remote.origin.url");
        ConfigKv::add_with_conn(
            &db,
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
            false,
        )
        .await
        .expect("seed remote.origin.fetch");
        ConfigKv::set_with_conn(&db, "user.name", "Persisted User", false)
            .await
            .expect("seed user.name");

        let scope = RequestScope::resolve(repo_root).expect("resolve sqlite repo scope");

        // Baseline without active CLI overrides: persisted rows only.
        let baseline_prefix = with_request_scope(Some(scope.clone()), async {
            ConfigKv::get_by_prefix("remote.temp.").await
        })
        .await
        .expect("baseline get_by_prefix");
        assert!(baseline_prefix.is_empty());

        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "REMOTE.temp.URL=https://example.invalid/repo.git",
                "remote.Temp.url=https://cased.invalid/repo.git",
                "remote.origin.fetch=+refs/tags/*:refs/tags/*",
                "REMOTE.origin.URL=https://override.invalid/origin.git",
                "USER.NAME=Override User",
            ])
            .expect("parse overrides"),
        );

        with_request_scope(Some(scope.clone()), async {
            with_cli_config_overrides(Arc::clone(&overrides), async {
                // Case-insensitive section/variable + case-sensitive subsection.
                let temp_entries = ConfigKv::get_by_prefix("remote.temp.")
                    .await
                    .expect("get_by_prefix remote.temp.");
                assert_eq!(
                    temp_entries,
                    vec![ConfigKvEntry {
                        key: "remote.temp.url".to_string(),
                        value: "https://example.invalid/repo.git".to_string(),
                        encrypted: false,
                    }]
                );

                let cased_entries = ConfigKv::get_by_prefix("REMOTE.Temp.")
                    .await
                    .expect("get_by_prefix REMOTE.Temp.");
                assert_eq!(
                    cased_entries,
                    vec![ConfigKvEntry {
                        key: "remote.Temp.url".to_string(),
                        value: "https://cased.invalid/repo.git".to_string(),
                        encrypted: false,
                    }]
                );

                // Multi-value order: persisted rows first, matching CLI overrides appended in argv order.
                let origin_entries = ConfigKv::get_by_prefix("remote.origin.")
                    .await
                    .expect("get_by_prefix remote.origin.");
                let fetch_values: Vec<&str> = origin_entries
                    .iter()
                    .filter(|e| e.key == "remote.origin.fetch")
                    .map(|e| e.value.as_str())
                    .collect();
                assert_eq!(
                    fetch_values,
                    vec![
                        "+refs/heads/*:refs/remotes/origin/*",
                        "+refs/tags/*:refs/tags/*",
                    ]
                );

                // list_all merges all active CLI overrides after persisted rows with canonical keys.
                let all_entries = ConfigKv::list_all().await.expect("list_all with overrides");
                let persisted_count = ConfigKv::list_all_with_conn(&db)
                    .await
                    .expect("list_all_with_conn")
                    .len();
                assert_eq!(all_entries.len(), persisted_count + 5);
                let tail: Vec<(&str, &str, bool)> = all_entries[persisted_count..]
                    .iter()
                    .map(|e| (e.key.as_str(), e.value.as_str(), e.encrypted))
                    .collect();
                assert_eq!(
                    tail,
                    vec![
                        ("remote.temp.url", "https://example.invalid/repo.git", false),
                        ("remote.Temp.url", "https://cased.invalid/repo.git", false),
                        ("remote.origin.fetch", "+refs/tags/*:refs/tags/*", false),
                        (
                            "remote.origin.url",
                            "https://override.invalid/origin.git",
                            false,
                        ),
                        ("user.name", "Override User", false),
                    ]
                );

                // Low-level persisted-only helper remains unaffected.
                assert!(
                    ConfigKv::get_by_prefix_with_conn(&db, "remote.temp.")
                        .await
                        .expect("get_by_prefix_with_conn")
                        .is_empty()
                );

                // all_remote_configs sees CLI-only remotes and prefers CLI override URL for existing remote.
                let remotes = ConfigKv::all_remote_configs()
                    .await
                    .expect("all_remote_configs");
                let remote_pairs: Vec<(&str, &str)> = remotes
                    .iter()
                    .map(|r| (r.name.as_str(), r.url.as_str()))
                    .collect();
                assert_eq!(
                    remote_pairs,
                    vec![
                        ("origin", "https://override.invalid/origin.git"),
                        ("temp", "https://example.invalid/repo.git"),
                        ("Temp", "https://cased.invalid/repo.git"),
                    ]
                );
            })
            .await;
        })
        .await;

        // Task isolation: concurrent tasks pinned to the same repo see only their own `-c` overrides.
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let scope_a = scope.clone();
        let b_a = Arc::clone(&barrier);
        let ov_a = Arc::new(
            CliConfigOverrides::parse_all(["remote.taska.url=https://a.invalid/repo.git"])
                .expect("parse a"),
        );
        let task_a = tokio::spawn(with_request_scope(
            Some(scope_a),
            with_cli_config_overrides(ov_a, async move {
                b_a.wait().await;
                let a_prefix = ConfigKv::get_by_prefix("remote.taska.")
                    .await
                    .expect("task_a own prefix");
                let b_prefix = ConfigKv::get_by_prefix("remote.taskb.")
                    .await
                    .expect("task_a foreign prefix");
                let all = ConfigKv::list_all().await.expect("task_a list_all");
                b_a.wait().await;
                (a_prefix, b_prefix, all)
            }),
        ));

        let scope_b = scope.clone();
        let b_b = Arc::clone(&barrier);
        let ov_b = Arc::new(
            CliConfigOverrides::parse_all(["remote.taskb.url=https://b.invalid/repo.git"])
                .expect("parse b"),
        );
        let task_b = tokio::spawn(with_request_scope(
            Some(scope_b),
            with_cli_config_overrides(ov_b, async move {
                b_b.wait().await;
                let a_prefix = ConfigKv::get_by_prefix("remote.taska.")
                    .await
                    .expect("task_b foreign prefix");
                let b_prefix = ConfigKv::get_by_prefix("remote.taskb.")
                    .await
                    .expect("task_b own prefix");
                b_b.wait().await;
                (a_prefix, b_prefix)
            }),
        ));

        let scope_c = scope.clone();
        let b_c = Arc::clone(&barrier);
        let task_unbound = tokio::spawn(with_request_scope(Some(scope_c), async move {
            b_c.wait().await;
            let a_prefix = ConfigKv::get_by_prefix("remote.taska.")
                .await
                .expect("unbound prefix a");
            let b_prefix = ConfigKv::get_by_prefix("remote.taskb.")
                .await
                .expect("unbound prefix b");
            b_c.wait().await;
            (a_prefix, b_prefix)
        }));

        let (a_own, a_foreign, a_all) = task_a.await.expect("join task_a");
        let (b_foreign, b_own) = task_b.await.expect("join task_b");
        let (u_a, u_b) = task_unbound.await.expect("join unbound");

        assert_eq!(a_own.len(), 1);
        assert_eq!(a_own[0].key, "remote.taska.url");
        assert!(a_foreign.is_empty());
        assert!(a_all.iter().any(|e| e.key == "remote.taska.url"));
        assert!(!a_all.iter().any(|e| e.key == "remote.taskb.url"));
        assert!(b_foreign.is_empty());
        assert_eq!(b_own.len(), 1);
        assert_eq!(b_own[0].key, "remote.taskb.url");
        assert!(u_a.is_empty());
        assert!(u_b.is_empty());

        // After scope exits, nothing was persisted.
        let post = with_request_scope(Some(scope), async {
            ConfigKv::get_by_prefix("remote.temp.").await
        })
        .await
        .expect("post get_by_prefix");
        assert!(post.is_empty());
        db.close().await.expect("close sqlite db");
    }

    #[cfg(feature = "storage-redb")]
    #[tokio::test]
    async fn cfg_pooled_get_by_prefix_and_list_all_merge_cli_overrides_redb() {
        use crate::{
            internal::worktree_scope::{RequestScope, with_request_scope},
            storage::runtime::{init_redb_repository_storage, open_repo_config_store_read_write},
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_root = tmp.path().join("repo");
        let dot_libra = repo_root.join(".libra");
        std::fs::create_dir_all(dot_libra.join("objects")).expect("mkdir objects");
        let _paths = init_redb_repository_storage(&dot_libra)
            .await
            .expect("init pure redb repo");

        {
            let store = open_repo_config_store_read_write(&dot_libra)
                .await
                .expect("open redb config rw");
            ConfigKv::set_with_store(
                store.as_ref(),
                "remote.origin.url",
                "https://persisted.invalid/origin.git",
                false,
            )
            .await
            .expect("seed redb remote.origin.url");
            ConfigKv::set_with_store(store.as_ref(), "user.name", "Redb User", false)
                .await
                .expect("seed redb user.name");
        }

        let scope = RequestScope::resolve(repo_root).expect("resolve redb repo scope");
        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "REMOTE.temp.URL=https://example.invalid/repo.git",
                "remote.Temp.url=https://cased.invalid/repo.git",
                "remote.origin.url=https://override.invalid/origin.git",
            ])
            .expect("parse overrides"),
        );

        with_request_scope(Some(scope.clone()), async {
            with_cli_config_overrides(overrides, async {
                let temp_entries = ConfigKv::get_by_prefix("remote.temp.")
                    .await
                    .expect("redb get_by_prefix remote.temp.");
                assert_eq!(
                    temp_entries,
                    vec![ConfigKvEntry {
                        key: "remote.temp.url".to_string(),
                        value: "https://example.invalid/repo.git".to_string(),
                        encrypted: false,
                    }]
                );

                let all_entries = ConfigKv::list_all()
                    .await
                    .expect("redb list_all with overrides");
                assert!(all_entries.iter().any(|e| {
                    e.key == "remote.temp.url"
                        && e.value == "https://example.invalid/repo.git"
                        && !e.encrypted
                }));
                assert!(all_entries.iter().any(|e| {
                    e.key == "remote.Temp.url"
                        && e.value == "https://cased.invalid/repo.git"
                        && !e.encrypted
                }));

                let remotes = ConfigKv::all_remote_configs()
                    .await
                    .expect("redb all_remote_configs");
                let remote_pairs: Vec<(&str, &str)> = remotes
                    .iter()
                    .map(|r| (r.name.as_str(), r.url.as_str()))
                    .collect();
                assert_eq!(
                    remote_pairs,
                    vec![
                        ("origin", "https://override.invalid/origin.git"),
                        ("temp", "https://example.invalid/repo.git"),
                        ("Temp", "https://cased.invalid/repo.git"),
                    ]
                );
            })
            .await;

            // Persisted store remains untouched after override scope exits.
            let post = ConfigKv::get_by_prefix("remote.temp.")
                .await
                .expect("redb post get_by_prefix");
            assert!(post.is_empty());
        })
        .await;
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Issue #557 Phase 2/Final: CO-10, CO-33, CO-35 unit gates
    // ─────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn cfg10_non_strict_value() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "custom.cfg10val", "persisted-value", false)
            .await
            .expect("seed persisted");
        loc_db.close().await.expect("close db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        assert_eq!(
            read_cascaded_config_value(target, "custom.cfg10val")
                .await
                .expect("baseline")
                .as_deref(),
            Some("persisted-value")
        );

        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "custom.cfg10val=first-override",
                "CUSTOM.CFG10VAL=  trimmed-last-override  ",
            ])
            .expect("parse overrides"),
        );
        with_cli_config_overrides(overrides, async {
            assert_eq!(
                read_cascaded_config_value(target, "custom.cfg10val")
                    .await
                    .expect("override hit")
                    .as_deref(),
                Some("trimmed-last-override")
            );
        })
        .await;

        // After override scope ends, persisted value is still read untouched.
        assert_eq!(
            read_cascaded_config_value(target, "custom.cfg10val")
                .await
                .expect("post scope")
                .as_deref(),
            Some("persisted-value")
        );
    }

    #[tokio::test]
    async fn cfg10_non_strict_empty() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "custom.cfg10empty", "persisted-fallback", false)
            .await
            .expect("seed persisted");
        loc_db.close().await.expect("close db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        for raw in ["custom.cfg10empty=", "custom.cfg10empty=   \t  "] {
            let overrides = Arc::new(CliConfigOverrides::parse_all([raw]).expect("parse"));
            with_cli_config_overrides(overrides, async {
                assert_eq!(
                    read_cascaded_config_value(target, "custom.cfg10empty")
                        .await
                        .expect("blank non-strict override must fall back")
                        .as_deref(),
                    Some("persisted-fallback"),
                    "failed for raw override {raw:?}"
                );
            })
            .await;
        }
    }

    #[tokio::test]
    async fn cfg33_decrypted_value() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        // Seed an encrypted row with undecryptable ciphertext and NO vault configured.
        ConfigKv::set_with_conn(&loc_db, "custom.cfg33dec", "not-valid-ciphertext", true)
            .await
            .expect("seed encrypted row");
        loc_db.close().await.expect("close db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        // Baseline without override fails trying to decrypt via vault.
        assert!(
            read_cascaded_config_value_decrypted(target, "custom.cfg33dec")
                .await
                .is_err(),
            "baseline encrypted row without vault must fail decryption"
        );

        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "custom.cfg33dec=first",
                "CUSTOM.CFG33DEC=  override-decrypted  ",
            ])
            .expect("parse overrides"),
        );
        with_cli_config_overrides(overrides, async {
            assert_eq!(
                read_cascaded_config_value_decrypted(target, "custom.cfg33dec")
                    .await
                    .expect("non-empty override must bypass vault decryption")
                    .as_deref(),
                Some("override-decrypted")
            );
        })
        .await;
    }

    #[tokio::test]
    async fn cfg33_decrypted_empty() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "custom.cfg33empty", "  persisted-plain  ", false)
            .await
            .expect("seed plain row");
        loc_db.close().await.expect("close db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        for raw in ["custom.cfg33empty=", "custom.cfg33empty=   "] {
            let overrides = Arc::new(CliConfigOverrides::parse_all([raw]).expect("parse"));
            with_cli_config_overrides(overrides, async {
                assert_eq!(
                    read_cascaded_config_value_decrypted(target, "custom.cfg33empty")
                        .await
                        .expect("empty override must fall back")
                        .as_deref(),
                    Some("persisted-plain"),
                    "failed for raw override {raw:?}"
                );
            })
            .await;
        }
    }

    #[tokio::test]
    async fn cfg35_no_override_default() {
        use crate::internal::{
            db::create_database,
            worktree_scope::{RequestScope, with_request_scope},
        };

        // Pure core helper preserves platform default when raw value is absent.
        assert_eq!(resolve_core_file_mode(None), Ok(cfg!(unix)));

        // End-to-end `core_file_mode()` in a clean repository with neither
        // override nor persisted setting returns the exact platform default.
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_root = tmp.path().join("repo");
        let dot_libra = repo_root.join(".libra");
        std::fs::create_dir_all(&dot_libra).expect("mkdir .libra");
        let db_path = dot_libra.join(DATABASE);
        let db = create_database(db_path.to_str().expect("utf8"))
            .await
            .expect("create repo db");
        db.close().await.expect("close db");

        let scope = RequestScope::resolve(repo_root).expect("resolve repo scope");
        let resolved = with_request_scope(Some(scope), async {
            with_cli_config_override_lease(None, core_file_mode()).await
        })
        .await
        .expect("core_file_mode without override");
        assert_eq!(resolved, cfg!(unix));
    }

    #[tokio::test]
    async fn cfg35_spelling_loop() {
        use crate::internal::{
            db::create_database,
            worktree_scope::{RequestScope, with_request_scope},
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_root = tmp.path().join("repo");
        let dot_libra = repo_root.join(".libra");
        std::fs::create_dir_all(&dot_libra).expect("mkdir .libra");
        let db_path = dot_libra.join(DATABASE);
        let db = create_database(db_path.to_str().expect("utf8"))
            .await
            .expect("create repo db");
        // Seed lowercase persisted `core.filemode=false`.
        ConfigKv::set_with_conn(&db, "core.filemode", "false", false)
            .await
            .expect("seed lowercase core.filemode");
        db.close().await.expect("close db");

        let scope = RequestScope::resolve(repo_root.clone()).expect("resolve scope");

        // Persisted lowercase `core.filemode` is honored via the spelling loop.
        let persisted_lower = with_request_scope(Some(scope.clone()), async {
            with_cli_config_override_lease(None, core_file_mode()).await
        })
        .await
        .expect("persisted lowercase");
        assert!(!persisted_lower);

        // Both override spellings (`core.filemode` and `core.fileMode`) behave identically.
        for (raw, expected) in [
            ("core.filemode=true", true),
            ("core.fileMode=true", true),
            ("core.filemode=false", false),
            ("core.fileMode=false", false),
            ("CORE.FILEMODE=true", true),
        ] {
            let overrides = Arc::new(CliConfigOverrides::parse_all([raw]).expect("parse"));
            let resolved = with_request_scope(Some(scope.clone()), async {
                with_cli_config_overrides(overrides, core_file_mode()).await
            })
            .await
            .expect("core_file_mode with override");
            assert_eq!(resolved, expected, "mismatch for override {raw:?}");
        }

        // Whitespace-only override under either spelling falls back to persisted lowercase `false`.
        for blank in ["core.fileMode=   ", "core.filemode="] {
            let overrides = Arc::new(CliConfigOverrides::parse_all([blank]).expect("parse"));
            let resolved = with_request_scope(Some(scope.clone()), async {
                with_cli_config_overrides(overrides, core_file_mode()).await
            })
            .await
            .expect("blank override falls back to spelling loop");
            assert!(!resolved, "blank override {blank:?} must fall back");
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Issue #557 Phase 2/Final (CO-11): Fresh reader unit gates
    // ─────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn cfg11_fresh_value() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "core.excludesFile", "/persisted/ignore", false)
            .await
            .expect("seed persisted excludesFile");
        loc_db.close().await.expect("close db");

        assert_eq!(
            read_cascaded_fresh_conn_at(Some(&loc_path), None, "core.excludesFile")
                .await
                .as_deref(),
            Some("/persisted/ignore")
        );

        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "core.excludesFile=/first/ignore",
                "CORE.EXCLUDESFILE=  /override/ignore  ",
            ])
            .expect("parse overrides"),
        );
        with_cli_config_overrides(overrides, async {
            assert_eq!(
                read_cascaded_fresh_conn_at(Some(&loc_path), None, "core.excludesFile")
                    .await
                    .as_deref(),
                Some("/override/ignore")
            );
            // Direct public fresh entry also returns trimmed override without repo lookup.
            assert_eq!(
                read_cascaded_config_value_fresh_conn("core.excludesFile")
                    .await
                    .as_deref(),
                Some("/override/ignore")
            );
        })
        .await;
    }

    #[tokio::test]
    async fn cfg11_fresh_empty() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "core.excludesFile", "/persisted/fallback", false)
            .await
            .expect("seed persisted");
        loc_db.close().await.expect("close db");

        for raw in ["core.excludesFile=", "core.excludesFile=   \t "] {
            let overrides = Arc::new(CliConfigOverrides::parse_all([raw]).expect("parse"));
            with_cli_config_overrides(overrides, async {
                assert_eq!(
                    read_cascaded_fresh_conn_at(Some(&loc_path), None, "core.excludesFile")
                        .await
                        .as_deref(),
                    Some("/persisted/fallback"),
                    "empty/blank fresh override {raw:?} must fall back to persisted value"
                );
            })
            .await;
        }
    }

    #[tokio::test]
    async fn cfg11_fresh_unusable() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        // Corrupt local DB file -> ScopeRead::Unusable.
        let bad_local = tmp.path().join("corrupt-local.db");
        std::fs::write(&bad_local, b"not a valid sqlite database").expect("write corrupt db");

        // Valid global DB containing a fallback value that must NOT be consulted on local Unusable.
        let glob_path = tmp.path().join("global.db");
        let glob_db = create_database(glob_path.to_str().expect("utf8"))
            .await
            .expect("create global db");
        ConfigKv::set_with_conn(
            &glob_db,
            "core.excludesFile",
            "/global/should-not-leak",
            false,
        )
        .await
        .expect("seed global");
        glob_db.close().await.expect("close global db");

        // Unrelated override misses `core.excludesFile` -> local Unusable MUST return None,
        // NOT fall back to global!
        let overrides =
            Arc::new(CliConfigOverrides::parse_all(["custom.unrelated=value"]).expect("parse"));
        with_cli_config_overrides(overrides, async {
            assert_eq!(
                read_cascaded_fresh_conn_at(
                    Some(&bad_local),
                    Some(&glob_path),
                    "core.excludesFile",
                )
                .await,
                None,
                "local Unusable must NOT fall back to global on override miss"
            );
        })
        .await;
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Issue #557 Phase 2/Final (CO-03): Prefix aggregate unit gates
    // ─────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn cfg03_prefix_match() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "mergetool.persisted.cmd", "true", false)
            .await
            .expect("seed persisted");
        loc_db.close().await.expect("close db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        let overrides = Arc::new(
            CliConfigOverrides::parse_all(["mergetool.cliTool.cmd=echo hi"]).expect("parse"),
        );
        with_cli_config_overrides(overrides, async {
            let keys = read_cascaded_config_keys_by_prefix_strict(target, "mergetool.")
                .await
                .expect("prefix query");
            assert!(keys.contains("mergetool.persisted.cmd"));
            assert!(keys.contains("mergetool.cliTool.cmd"));
        })
        .await;
    }

    #[tokio::test]
    async fn cfg03_prefix_nonmatch() {
        let target = LocalIdentityTarget::None;
        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "merge.tool=vimdiff",
                "mergetoolx.foo.cmd=true",
                "custom.mergetool.cmd=true",
            ])
            .expect("parse"),
        );
        with_cli_config_overrides(overrides, async {
            let keys = read_cascaded_config_keys_by_prefix_strict(target, "mergetool.")
                .await
                .expect("prefix query");
            assert!(!keys.contains("merge.tool"));
            assert!(!keys.contains("mergetoolx.foo.cmd"));
            assert!(!keys.contains("custom.mergetool.cmd"));
        })
        .await;
    }

    #[tokio::test]
    async fn cfg03_prefix_case() {
        let target = LocalIdentityTarget::None;
        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "MERGETOOL.MyTool.CMD=cmd1",
                "MergeTool.mytool.path=/bin/true",
            ])
            .expect("parse"),
        );
        with_cli_config_overrides(overrides, async {
            // Entire prefix comparison is ASCII case-insensitive per existing `config_key_has_prefix`.
            let keys_lower =
                read_cascaded_config_keys_by_prefix_strict(target, "mergetool.mytool.")
                    .await
                    .expect("lower prefix");
            assert!(keys_lower.contains("MERGETOOL.MyTool.CMD"));
            assert!(keys_lower.contains("MergeTool.mytool.path"));

            let keys_upper =
                read_cascaded_config_keys_by_prefix_strict(target, "MERGETOOL.MYTOOL.")
                    .await
                    .expect("upper prefix");
            assert!(keys_upper.contains("MERGETOOL.MyTool.CMD"));
            assert!(keys_upper.contains("MergeTool.mytool.path"));
        })
        .await;
    }

    #[tokio::test]
    async fn cfg03_original_key_set() {
        let target = LocalIdentityTarget::None;
        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "mergetool.Foo.cmd=first",
                "mergetool.Foo.cmd=second",
                "MERGETOOL.Foo.CMD=third",
            ])
            .expect("parse"),
        );
        with_cli_config_overrides(overrides, async {
            let keys = read_cascaded_config_keys_by_prefix_strict(target, "mergetool.")
                .await
                .expect("prefix query");
            // Preserves raw string BTreeSet contract: identical strings deduplicate while distinct
            // raw-key spellings remain separate entries.
            assert!(keys.contains("mergetool.Foo.cmd"));
            assert!(keys.contains("MERGETOOL.Foo.CMD"));
            let matched: Vec<&String> = keys
                .iter()
                .filter(|k| k.eq_ignore_ascii_case("mergetool.foo.cmd"))
                .collect();
            assert_eq!(matched.len(), 2);
        })
        .await;
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Issue #557 Phase 2/Final (CO-12): Subsection aggregate unit gates
    // ─────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn cfg12_last_wins() {
        let target = LocalIdentityTarget::None;
        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "merge.custom.driver=first-cmd",
                "MERGE.custom.DRIVER=second-cmd",
                "merge.custom.driver=final-cmd",
            ])
            .expect("parse"),
        );
        with_cli_config_overrides(overrides, async {
            let map = read_cascaded_subsection_values_strict(target, "merge", "driver")
                .await
                .expect("subsection query");
            assert_eq!(map.get("custom").map(String::as_str), Some("final-cmd"));
        })
        .await;
    }

    #[tokio::test]
    async fn cfg12_case() {
        let target = LocalIdentityTarget::None;
        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "merge.Alpha.driver=upper-alpha",
                "merge.alpha.driver=lower-alpha",
            ])
            .expect("parse"),
        );
        with_cli_config_overrides(overrides, async {
            let map = read_cascaded_subsection_values_strict(target, "merge", "driver")
                .await
                .expect("subsection query");
            assert_eq!(map.get("Alpha").map(String::as_str), Some("upper-alpha"));
            assert_eq!(map.get("alpha").map(String::as_str), Some("lower-alpha"));
        })
        .await;
    }

    #[tokio::test]
    async fn cfg12_dotted() {
        let target = LocalIdentityTarget::None;
        let overrides = Arc::new(
            CliConfigOverrides::parse_all(["MERGE.corp.Prod.v2.DRIVER=dotted-cmd"]).expect("parse"),
        );
        with_cli_config_overrides(overrides, async {
            let map = read_cascaded_subsection_values_strict(target, "merge", "driver")
                .await
                .expect("subsection query");
            assert_eq!(
                map.get("corp.Prod.v2").map(String::as_str),
                Some("dotted-cmd")
            );
        })
        .await;
    }

    #[tokio::test]
    async fn cfg12_empty() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "merge.emptySub.driver", "persisted-cmd", false)
            .await
            .expect("seed persisted");
        loc_db.close().await.expect("close db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        let overrides =
            Arc::new(CliConfigOverrides::parse_all(["merge.emptySub.driver="]).expect("parse"));
        with_cli_config_overrides(overrides, async {
            let map = read_cascaded_subsection_values_strict(target, "merge", "driver")
                .await
                .expect("subsection query");
            assert_eq!(
                map.get("emptySub").map(String::as_str),
                Some(""),
                "present-empty override must be preserved and must not fall back to persisted"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn cfg12_shadow_before_decrypt() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        // Undecryptable ciphertext with encrypted=true and no vault configured.
        ConfigKv::set_with_conn(&loc_db, "merge.brokenEnc.driver", "bad-ciphertext", true)
            .await
            .expect("seed encrypted row");
        loc_db.close().await.expect("close db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        // Without override, decrypting the encrypted row fails closed.
        assert!(
            read_cascaded_subsection_values_strict(target, "merge", "driver")
                .await
                .is_err(),
            "unshadowed undecryptable row must error"
        );

        let overrides = Arc::new(
            CliConfigOverrides::parse_all(["MERGE.brokenEnc.DRIVER=plain-override"])
                .expect("parse"),
        );
        with_cli_config_overrides(overrides, async {
            let map = read_cascaded_subsection_values_strict(target, "merge", "driver")
                .await
                .expect("shadowed encrypted row must be filtered BEFORE decryption");
            assert_eq!(
                map.get("brokenEnc").map(String::as_str),
                Some("plain-override")
            );
        })
        .await;
    }

    #[tokio::test]
    async fn cfg12_unshadowed() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let loc_path = tmp.path().join("local.db");
        let loc_db = create_database(loc_path.to_str().expect("utf8"))
            .await
            .expect("create local db");
        ConfigKv::set_with_conn(&loc_db, "merge.keepLocal.driver", "local-driver", false)
            .await
            .expect("seed keepLocal");
        ConfigKv::set_with_conn(&loc_db, "merge.shadowed.driver", "local-old", false)
            .await
            .expect("seed shadowed");
        loc_db.close().await.expect("close db");

        let target = LocalIdentityTarget::ExplicitDb(&loc_path);
        let overrides = Arc::new(
            CliConfigOverrides::parse_all([
                "merge.shadowed.driver=cli-new",
                "merge.added.driver=cli-added",
            ])
            .expect("parse"),
        );
        with_cli_config_overrides(overrides, async {
            let map = read_cascaded_subsection_values_strict(target, "merge", "driver")
                .await
                .expect("subsection query");
            assert_eq!(
                map.get("keepLocal").map(String::as_str),
                Some("local-driver")
            );
            assert_eq!(map.get("shadowed").map(String::as_str), Some("cli-new"));
            assert_eq!(map.get("added").map(String::as_str), Some("cli-added"));
        })
        .await;

        // Also verify unshadowed undecryptable local subsection still fails closed
        // when a DIFFERENT subsection is overridden.
        let bad_path = tmp.path().join("bad.db");
        let bad_db = create_database(bad_path.to_str().expect("utf8"))
            .await
            .expect("create bad db");
        ConfigKv::set_with_conn(&bad_db, "merge.unshadowedEnc.driver", "bad-cipher", true)
            .await
            .expect("seed unshadowed encrypted row");
        bad_db.close().await.expect("close bad db");

        let other_ov =
            Arc::new(CliConfigOverrides::parse_all(["merge.other.driver=ok"]).expect("parse"));
        with_cli_config_overrides(other_ov, async {
            assert!(
                read_cascaded_subsection_values_strict(
                    LocalIdentityTarget::ExplicitDb(&bad_path),
                    "merge",
                    "driver",
                )
                .await
                .is_err(),
                "unshadowed encrypted subsection must retain fail-closed error policy"
            );
        })
        .await;
    }
}

#[cfg(test)]
mod valueless_config_tests {
    use super::*;

    #[test]
    fn cli_override_parses_valueless_and_rejects_malformed_or_protected() {
        let valueless =
            ConfigOverrideEntry::parse("log.decorate").expect("valueless dotted key parses");
        assert!(valueless.is_valueless);
        assert_eq!(valueless.value, "");
        assert_eq!(valueless.effective_value(), None);
        let kv = valueless.to_config_kv_entry();
        assert!(kv.is_valueless());
        assert_eq!(kv.effective_value(), None);

        let empty = ConfigOverrideEntry::parse("log.decorate=").expect("present-empty key parses");
        assert!(!empty.is_valueless);
        assert_eq!(empty.value, "");
        assert_eq!(empty.effective_value(), Some(""));
        let empty_kv = empty.to_config_kv_entry();
        assert!(!empty_kv.is_valueless());
        assert_eq!(empty_kv.effective_value(), Some(""));

        assert_eq!(
            ConfigOverrideEntry::parse("nodot"),
            Err(ConfigOverrideParseError::MissingDot)
        );
        assert_eq!(
            ConfigOverrideEntry::parse(".var"),
            Err(ConfigOverrideParseError::EmptySection)
        );
        assert_eq!(
            ConfigOverrideEntry::parse("core."),
            Err(ConfigOverrideParseError::EmptyVariable)
        );
        assert_eq!(
            ConfigOverrideEntry::parse("1core.var"),
            Err(ConfigOverrideParseError::InvalidSectionStart)
        );
        for protected in [
            "vault.env.foo",
            "core.objectformat",
            "upgrade.mode",
            "user.password",
        ] {
            assert!(
                matches!(
                    ConfigOverrideEntry::parse(protected),
                    Err(ConfigOverrideParseError::ProtectedKey { .. })
                ),
                "valueless protected key {protected} must be rejected"
            );
        }

        assert_eq!(parse_git_bool(VALUELESS_CONFIG_SENTINEL), Some(true));
        assert_eq!(parse_git_config_bool(VALUELESS_CONFIG_SENTINEL), Some(true));
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    async fn sqlite_config_kv_roundtrips_valueless_entry() {
        use crate::internal::db::create_database;

        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("valueless.db");
        let db = create_database(db_path.to_str().expect("utf8"))
            .await
            .expect("create db");
        ConfigKv::set_valueless_with_conn(&db, "log.decorate")
            .await
            .expect("set valueless");
        ConfigKv::set_with_conn(&db, "log.empty", "", false)
            .await
            .expect("set empty");

        let entry = ConfigKv::get_with_conn(&db, "log.decorate")
            .await
            .expect("get")
            .expect("present");
        assert!(entry.is_valueless());
        assert_eq!(entry.effective_value(), None);
        assert_eq!(
            ConfigKv::get_bool_with_conn(&db, "log.decorate")
                .await
                .expect("get_bool"),
            Some(true)
        );
        assert!(
            ConfigKv::get_int_with_conn(&db, "log.decorate")
                .await
                .is_err(),
            "valueless key must fail integer parsing"
        );

        let ci = ConfigKv::get_var_case_insensitive_with_conn(&db, "log.", "DECORATE")
            .await
            .expect("case-insensitive get")
            .expect("present");
        assert!(ci.is_valueless());

        let empty = ConfigKv::get_with_conn(&db, "log.empty")
            .await
            .expect("get empty")
            .expect("present");
        assert!(!empty.is_valueless());
        assert_eq!(empty.effective_value(), Some(""));
        db.close().await.expect("close");
    }

    #[cfg(feature = "storage-redb")]
    #[tokio::test]
    async fn redb_config_store_roundtrips_valueless_entry() {
        use crate::storage::redb::RedbConfigStore;

        let tmp = tempfile::tempdir().expect("tempdir");
        let redb_path = tmp.path().join("git.redb");
        let store = RedbConfigStore::create(&redb_path, DatabaseRole::Repository)
            .expect("create redb config store");
        ConfigKv::set_valueless_with_store(&store, "log.decorate")
            .await
            .expect("set valueless");
        ConfigKv::set_with_store(&store, "log.empty", "", false)
            .await
            .expect("set empty");

        let entry = ConfigKv::get_with_store(&store, "log.decorate")
            .await
            .expect("get")
            .expect("present");
        assert!(entry.is_valueless());
        assert_eq!(entry.effective_value(), None);
        assert_eq!(
            ConfigKv::get_bool_with_store(&store, "log.decorate")
                .await
                .expect("get_bool"),
            Some(true)
        );
        let ci = ConfigKv::get_var_case_insensitive_with_store(&store, "log.", "DECORATE")
            .await
            .expect("case-insensitive get")
            .expect("present");
        assert!(ci.is_valueless());

        let empty = ConfigKv::get_with_store(&store, "log.empty")
            .await
            .expect("get empty")
            .expect("present");
        assert!(!empty.is_valueless());
        assert_eq!(empty.effective_value(), Some(""));
    }
}

#[cfg(test)]
mod gpg_internal_key_tests {
    use super::is_vault_internal_key;

    /// plan-20260921 ADR-VG-02: the imported GPG secret slot is an internal
    /// credential on every read path, while the public metadata stays readable.
    #[test]
    fn vault_gpg_seckey_enc_is_internal_key() {
        for key in [
            "vault.gpg.seckey_enc",
            "VAULT.GPG.SECKEY_ENC",
            "Vault.Gpg.Seckey_Enc",
        ] {
            assert!(is_vault_internal_key(key), "{key} must be internal");
        }
        for key in [
            "vault.gpg.pubkey",
            "vault.gpg.source",
            "vault.gpg.fingerprint",
            "vault.gpg.signing_key_id",
            "vault.gpg.generated_key_name",
            "vault.gpg.generated_pubkey",
            "vault.gpg.history.ABC.pubkey",
            "vault.gpg.imported_at",
            "vault.gpg.uid",
        ] {
            assert!(!is_vault_internal_key(key), "{key} must stay readable");
        }
    }
}

#[cfg(test)]
mod include_and_alias_gic_tests {
    use std::fs;

    use super::{
        CliConfigOverrides, ConfigIncludeContext, LocalIdentityTarget, MAX_CONFIG_INCLUDE_DEPTH,
        build_shell_alias_command, compute_git_prefix, current_cli_config_entries_expanded,
        escape_windows_cmd_arg, expand_cli_config_overrides_with_includes,
        format_windows_shell_alias_command, normalize_slashes, parse_git_ini_text_strict,
        prepare_shell_alias_invocation, read_branch_name_for_storage,
        resolve_alias_value_with_git_fallback, with_cli_config_overrides,
    };

    #[test]
    fn parse_git_ini_supports_inline_section_and_reports_bad_line() {
        let parsed = parse_git_ini_text_strict(
            "[alias] aliasedinit = init\n[user]\n\tname = \"Ada \\\"Lovelace\\\"\"\n",
            std::path::Path::new("/tmp/test.ini"),
        )
        .expect("inline section must parse");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].raw_key, "alias.aliasedinit");
        assert_eq!(parsed[0].value, "init");
        assert_eq!(parsed[1].raw_key, "user.name");
        assert_eq!(parsed[1].value, "Ada \"Lovelace\"");

        let err = parse_git_ini_text_strict(
            "this is not valid config\n",
            std::path::Path::new("/tmp/bad.ini"),
        )
        .expect_err("malformed line 1 must fail");
        assert_eq!(
            err.to_string(),
            "fatal: bad config line 1 in file /tmp/bad.ini"
        );
    }

    #[cfg(windows)]
    #[test]
    fn include_if_gitdir_matches_windows_absolute_tilde_and_verbatim_paths() {
        use super::{expand_tilde_path, matches_include_if_condition_inner};

        let tilde_work = expand_tilde_path("~/work/");
        let tilde_ctx = ConfigIncludeContext {
            git_dir: Some(tilde_work.join(".libra")),
            ..ConfigIncludeContext::default()
        };
        assert!(
            matches_include_if_condition_inner("gitdir:~/work/", &tilde_ctx, None, false)
                .expect("tilde gitdir condition")
        );

        let verbatim_ctx = ConfigIncludeContext {
            git_dir: Some(std::path::PathBuf::from(r"\\?\D:\work\.libra")),
            ..ConfigIncludeContext::default()
        };
        assert!(
            matches_include_if_condition_inner("gitdir:D:/work/", &verbatim_ctx, None, false)
                .expect("drive-root gitdir condition")
        );
        assert!(
            matches_include_if_condition_inner("gitdir/i:d:/WORK/", &verbatim_ctx, None, false)
                .expect("case-insensitive gitdir condition")
        );
        assert!(
            !matches_include_if_condition_inner("gitdir:d:/WORK/", &verbatim_ctx, None, false)
                .expect("case-sensitive directory condition")
        );
    }

    #[test]
    fn include_path_and_include_if_onbranch_and_gitdir_evaluate_inline() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let inc1 = tmp.path().join("inc1.ini");
        let inc2 = tmp.path().join("inc2.ini");
        let inc3 = tmp.path().join("inc3.ini");
        fs::write(&inc1, "[demo]\n\ta = from-inc1\n\tshared = first\n").expect("write inc1");
        fs::write(&inc2, "[demo]\n\tb = on-feature\n\tshared = second\n").expect("write inc2");
        fs::write(&inc3, "[demo]\n\tc = gitdir-match\n").expect("write inc3");

        let repo_gitdir = tmp.path().join("work").join(".libra");
        fs::create_dir_all(&repo_gitdir).expect("mkdir gitdir");

        let gitdir_pattern = normalize_slashes(&tmp.path().join("work"));
        let overrides = CliConfigOverrides::parse_all(&[
            format!("include.path={}", inc1.display()),
            format!("includeIf.onbranch:feat/**.path={}", inc2.display()),
            format!(
                "includeIf.onbranch:other.path={}",
                tmp.path().join("bad.ini").display()
            ),
            format!("includeIf.gitdir:{gitdir_pattern}/.path={}", inc3.display()),
        ])
        .expect("parse overrides");
        fs::write(tmp.path().join("bad.ini"), "BROKEN LINE\n").expect("write bad");

        let ctx = ConfigIncludeContext {
            branch: Some("feat/sub/topic".to_string()),
            branch_error: None,
            git_dir: Some(repo_gitdir.clone()),
        };
        let expanded =
            expand_cli_config_overrides_with_includes(&overrides, &ctx).expect("expand includes");
        let last = |k: &str| {
            expanded
                .iter()
                .rev()
                .find(|e| e.identity.matches_key(k))
                .map(|e| e.value.as_str())
        };
        assert_eq!(last("demo.a"), Some("from-inc1"));
        assert_eq!(last("demo.b"), Some("on-feature"));
        assert_eq!(last("demo.shared"), Some("second"));
        assert_eq!(last("demo.c"), Some("gitdir-match"));

        // Switching branch to `other` activates `bad.ini` and fails closed with exact Git line error.
        let other_ctx = ConfigIncludeContext {
            branch: Some("other".to_string()),
            branch_error: None,
            git_dir: Some(repo_gitdir),
        };
        let err = expand_cli_config_overrides_with_includes(&overrides, &other_ctx)
            .expect_err("matching branch must fail on bad config line");
        assert!(
            err.to_string().contains("fatal: bad config line 1 in file"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn include_enforces_depth_limit_cycle_detection_and_missing_vs_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // 1. Cycle detection
        let a = tmp.path().join("a.ini");
        let b = tmp.path().join("b.ini");
        fs::write(
            &a,
            format!("[include]\n\tpath = {}\n", normalize_slashes(&b)),
        )
        .expect("write a");
        fs::write(
            &b,
            format!("[include]\n\tpath = {}\n", normalize_slashes(&a)),
        )
        .expect("write b");
        let ov_cycle = CliConfigOverrides::parse_all(&[format!("include.path={}", a.display())])
            .expect("parse cycle");
        let err =
            expand_cli_config_overrides_with_includes(&ov_cycle, &ConfigIncludeContext::default())
                .expect_err("cycle must fail");
        assert!(
            err.to_string().contains("exceeded maximum include depth"),
            "unexpected cycle error: {err}"
        );

        // 2. Depth limit > MAX_CONFIG_INCLUDE_DEPTH (10)
        for i in 0..=(MAX_CONFIG_INCLUDE_DEPTH + 1) {
            let cur = tmp.path().join(format!("d{i}.ini"));
            let next = tmp.path().join(format!("d{}.ini", i + 1));
            fs::write(
                &cur,
                format!("[include]\n\tpath = {}\n", normalize_slashes(&next)),
            )
            .expect("write d");
        }
        let ov_depth = CliConfigOverrides::parse_all(&[format!(
            "include.path={}",
            tmp.path().join("d0.ini").display()
        )])
        .expect("parse depth");
        let err =
            expand_cli_config_overrides_with_includes(&ov_depth, &ConfigIncludeContext::default())
                .expect_err("excessive depth must fail");
        assert!(
            err.to_string().contains("exceeded maximum include depth"),
            "unexpected depth error: {err}"
        );

        // 3. Missing regular file is silently ignored (Git parity)
        let missing = tmp.path().join("does-not-exist.ini");
        let ov_missing =
            CliConfigOverrides::parse_all(&[format!("include.path={}", missing.display())])
                .expect("parse missing");
        expand_cli_config_overrides_with_includes(&ov_missing, &ConfigIncludeContext::default())
            .expect("missing include target must be ignored");

        // 4. Directory target fails closed
        let dir_target = tmp.path().join("subdir");
        fs::create_dir(&dir_target).expect("mkdir");
        let ov_dir =
            CliConfigOverrides::parse_all(&[format!("include.path={}", dir_target.display())])
                .expect("parse dir");
        assert!(
            expand_cli_config_overrides_with_includes(&ov_dir, &ConfigIncludeContext::default())
                .is_err(),
            "directory include target must fail closed"
        );

        // 5. Both dangling AND valid symlinks + FIFOs fail closed (Unix)
        #[cfg(unix)]
        {
            use std::{ffi::CString, os::unix::ffi::OsStrExt};

            let dangling = tmp.path().join("dangling.ini");
            std::os::unix::fs::symlink(tmp.path().join("nonexistent-target"), &dangling)
                .expect("dangling symlink");
            let ov_sym =
                CliConfigOverrides::parse_all(&[format!("include.path={}", dangling.display())])
                    .expect("parse dangling symlink");
            let err = expand_cli_config_overrides_with_includes(
                &ov_sym,
                &ConfigIncludeContext::default(),
            )
            .expect_err("dangling symlink include target must fail closed");
            assert!(
                err.to_string().contains("refusing symlink config include"),
                "unexpected dangling symlink error: {err}"
            );

            let valid_target = tmp.path().join("real-secret.ini");
            fs::write(&valid_target, "[demo]\n\tleaked = should-not-load\n")
                .expect("write real target");
            let valid_link = tmp.path().join("valid-link.ini");
            std::os::unix::fs::symlink(&valid_target, &valid_link).expect("valid symlink");
            let ov_valid_sym =
                CliConfigOverrides::parse_all(&[format!("include.path={}", valid_link.display())])
                    .expect("parse valid symlink");
            let err = expand_cli_config_overrides_with_includes(
                &ov_valid_sym,
                &ConfigIncludeContext::default(),
            )
            .expect_err("valid symlink include target must fail closed");
            assert!(
                err.to_string().contains("refusing symlink config include"),
                "unexpected valid symlink error: {err}"
            );

            let fifo_path = tmp.path().join("include.fifo");
            let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).expect("cstring fifo");
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            let ov_fifo =
                CliConfigOverrides::parse_all(&[format!("include.path={}", fifo_path.display())])
                    .expect("parse fifo");
            assert!(
                expand_cli_config_overrides_with_includes(
                    &ov_fifo,
                    &ConfigIncludeContext::default()
                )
                .is_err(),
                "FIFO include target must fail closed without blocking"
            );
        }
    }

    #[test]
    fn shell_alias_prefix_and_command_helpers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let nested = root.join("sub").join("dir");
        fs::create_dir_all(&nested).expect("mkdir");

        assert_eq!(compute_git_prefix(root, root), "");
        assert_eq!(compute_git_prefix(root, &nested), "sub/dir/");

        #[cfg(unix)]
        {
            let inv = prepare_shell_alias_invocation(
                "!f() { printf '%s|%s' \"$1\" \"$2\"; }; f",
                vec!["alpha".into(), "beta".into()],
            );
            assert_eq!(inv.shell_body, "f() { printf '%s|%s' \"$1\" \"$2\"; }; f");
            let mut cmd = build_shell_alias_command(&inv).expect("build shell alias command");
            let out = cmd.output().expect("run shell alias command");
            assert!(out.status.success());
            assert_eq!(String::from_utf8_lossy(&out.stdout), "alpha|beta");
        }

        let echo_inv = prepare_shell_alias_invocation("!echo hi", vec!["foo".into(), "bar".into()]);
        let mut echo_cmd = build_shell_alias_command(&echo_inv).expect("build echo shell alias");
        let echo_out = echo_cmd.output().expect("run echo shell alias");
        assert!(echo_out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&echo_out.stdout).trim_end_matches(['\r', '\n']),
            "hi foo bar"
        );

        // NUL bytes in forwarded args must be rejected on every platform.
        let nul_inv = prepare_shell_alias_invocation("!echo", vec!["bad\0arg".into()]);
        assert!(
            build_shell_alias_command(&nul_inv).is_err(),
            "NUL byte in forwarded shell alias arg must fail"
        );
    }

    #[test]
    fn windows_shell_alias_escaping_blocks_metacharacters_env_expansion_and_controls() {
        assert_eq!(escape_windows_cmd_arg("").expect("empty"), "\"\"");
        assert_eq!(escape_windows_cmd_arg("plain").expect("plain"), "plain");

        // Command-injection metacharacters must never remain unquoted outside `"..."`.
        let cmd_amp =
            format_windows_shell_alias_command("echo", &["& echo PWNED".into()]).expect("escape &");
        assert_eq!(cmd_amp, "echo \"& echo PWNED\"");

        let cmd_and =
            format_windows_shell_alias_command("echo", &["&& calc".into()]).expect("escape &&");
        assert_eq!(cmd_and, "echo \"&& calc\"");

        let cmd_pipe =
            format_windows_shell_alias_command("echo", &["| whoami".into()]).expect("escape |");
        assert_eq!(cmd_pipe, "echo \"| whoami\"");

        let cmd_redir =
            format_windows_shell_alias_command("echo", &["> evil.txt".into()]).expect("escape >");
        assert_eq!(cmd_redir, "echo \"> evil.txt\"");

        let cmd_parens = format_windows_shell_alias_command("echo", &["(a;b,c=d^e\tf)".into()])
            .expect("escape grouping/delims");
        assert_eq!(cmd_parens, "echo \"(a;b,c=d^e\tf)\"");

        // Environment variable expansion (`%SECRET%`) and delayed expansion (`!SECRET!`)
        // must break out of double quotes and caret-escape `%` / `!` so cmd.exe cannot expand them.
        let cmd_pct =
            format_windows_shell_alias_command("echo", &["%SECRET%".into()]).expect("escape %");
        assert_eq!(cmd_pct, "echo ^%\"SECRET\"^%");
        assert!(
            !cmd_pct.contains("%SECRET%"),
            "raw %SECRET% expansion token must never remain: {cmd_pct}"
        );

        let cmd_bang =
            format_windows_shell_alias_command("echo", &["!SECRET!".into()]).expect("escape !");
        assert_eq!(cmd_bang, "echo ^!\"SECRET\"^!");
        assert!(
            !cmd_bang.contains("!SECRET!"),
            "raw !SECRET! delayed expansion token must never remain: {cmd_bang}"
        );

        // Embedded double quotes must not allow breaking out of quotes to expose `&`.
        let cmd_quoted = format_windows_shell_alias_command("echo", &["\"quoted & bad\"".into()])
            .expect("escape embedded quotes");
        assert_eq!(cmd_quoted, "echo \\^\"\"quoted & bad\"\\^\"");

        // Trailing backslashes before a closing quote must be doubled for MSVCRT.
        assert_eq!(
            escape_windows_cmd_arg("a\\\"b").expect("escape backslash+quote"),
            "\"a\\\\\"\\^\"\"b\""
        );
        assert_eq!(
            escape_windows_cmd_arg("dir with space\\").expect("escape trailing backslash"),
            "\"dir with space\\\\\""
        );

        // Control characters (`\n`, `\r`, `\0`) must be rejected fail-closed.
        for bad in ["line1\nline2", "line1\rline2", "has\0nul"] {
            assert!(
                format_windows_shell_alias_command("echo", &[bad.into()]).is_err(),
                "control character in {bad:?} must be rejected"
            );
        }
        assert!(
            format_windows_shell_alias_command("echo\0bad", &[]).is_err(),
            "NUL byte in shell_body must be rejected"
        );
    }

    #[tokio::test]
    async fn include_if_onbranch_propagates_storage_errors_and_handles_detached_and_outside_repo() {
        use std::sync::Arc;

        let tmp = tempfile::tempdir().expect("tempdir");
        let inc_file = tmp.path().join("branch.ini");
        fs::write(&inc_file, "[demo]\n\tonbranch = loaded\n").expect("write branch.ini");
        let overrides = Arc::new(
            CliConfigOverrides::parse_all(&[format!(
                "includeIf.onbranch:*.path={}",
                inc_file.display()
            )])
            .expect("parse overrides"),
        );

        // 1. Outside any repository (`LocalIdentityTarget::None`) cleanly evaluates to false.
        with_cli_config_overrides(Arc::clone(&overrides), async {
            let expanded = current_cli_config_entries_expanded(LocalIdentityTarget::None)
                .await
                .expect("outside repo must evaluate onbranch to false without error");
            assert!(
                !expanded
                    .iter()
                    .any(|e| e.identity.matches_key("demo.onbranch")),
                "outside repo must not load onbranch include"
            );
        })
        .await;

        // 2. Corrupt SQLite repository database (`libra.db`) must fail closed on `onbranch:*`.
        let corrupt_sqlite_storage = tmp.path().join("corrupt-sqlite").join(".libra");
        fs::create_dir_all(&corrupt_sqlite_storage).expect("mkdir corrupt sqlite");
        let corrupt_db = corrupt_sqlite_storage.join("libra.db");
        fs::write(&corrupt_db, b"this is not a valid sqlite database").expect("write corrupt db");
        assert!(
            read_branch_name_for_storage(&corrupt_sqlite_storage)
                .await
                .is_err(),
            "corrupt SQLite DB must return Err from read_branch_name_for_storage"
        );
        with_cli_config_overrides(Arc::clone(&overrides), async {
            let err =
                current_cli_config_entries_expanded(LocalIdentityTarget::ExplicitDb(&corrupt_db))
                    .await
                    .expect_err("corrupt SQLite DB must fail closed for includeIf.onbranch");
            assert!(
                err.to_string().contains("includeIf.onbranch:*"),
                "unexpected corrupt SQLite onbranch error: {err}"
            );
        })
        .await;

        // 3. Corrupt `storage-format.json` manifest fails closed on both SQLite and Redb builds.
        let corrupt_manifest_storage = tmp.path().join("corrupt-manifest").join(".libra");
        fs::create_dir_all(&corrupt_manifest_storage).expect("mkdir corrupt manifest");
        fs::write(
            corrupt_manifest_storage.join("storage-format.json"),
            b"{invalid json",
        )
        .expect("write corrupt manifest");
        assert!(
            read_branch_name_for_storage(&corrupt_manifest_storage)
                .await
                .is_err(),
            "corrupt storage-format.json must return Err"
        );
        let manifest_db_probe = corrupt_manifest_storage.join("libra.db");
        with_cli_config_overrides(Arc::clone(&overrides), async {
            assert!(
                current_cli_config_entries_expanded(LocalIdentityTarget::ExplicitDb(
                    &manifest_db_probe
                ))
                .await
                .is_err(),
                "corrupt storage-format.json must fail closed for includeIf.onbranch"
            );
        })
        .await;

        // 4. Corrupt Redb git database fails closed on Redb builds.
        #[cfg(feature = "storage-redb")]
        {
            let corrupt_redb_storage = tmp.path().join("corrupt-redb").join(".libra");
            fs::create_dir_all(corrupt_redb_storage.join("redb")).expect("mkdir redb");
            let manifest = crate::storage::manifest::StorageFormatManifest::new_redb_finalized(1)
                .expect("build redb manifest");
            fs::write(
                corrupt_redb_storage.join("storage-format.json"),
                serde_json::to_vec(&manifest).expect("serialize manifest"),
            )
            .expect("write manifest");
            fs::write(
                corrupt_redb_storage
                    .join("redb")
                    .join("git.gen-00000001.redb"),
                b"corrupt redb bytes",
            )
            .expect("write corrupt redb");
            assert!(
                read_branch_name_for_storage(&corrupt_redb_storage)
                    .await
                    .is_err(),
                "corrupt Redb git store must return Err"
            );
            let redb_db_probe = corrupt_redb_storage.join("libra.db");
            with_cli_config_overrides(Arc::clone(&overrides), async {
                assert!(
                    current_cli_config_entries_expanded(LocalIdentityTarget::ExplicitDb(
                        &redb_db_probe
                    ))
                    .await
                    .is_err(),
                    "corrupt Redb store must fail closed for includeIf.onbranch"
                );
            })
            .await;
        }

        // 5. Detached HEAD in a valid repository cleanly resolves to `Ok(None)` (not an error).
        #[cfg(feature = "storage-sqlite")]
        {
            use crate::internal::db::create_database;

            let detached_storage = tmp.path().join("detached-sqlite").join(".libra");
            fs::create_dir_all(&detached_storage).expect("mkdir detached");
            let detached_db_path = detached_storage.join("libra.db");
            let db = create_database(detached_db_path.to_str().expect("utf8"))
                .await
                .expect("create detached sqlite db");
            let detached_oid =
                git_internal::hash::ObjectHash::from_bytes(&[0x11; 20]).expect("sha1 oid");
            crate::internal::head::Head::update_with_conn(
                &db,
                crate::internal::head::Head::Detached(detached_oid),
                None,
            )
            .await;
            db.close().await.expect("close db");

            assert_eq!(
                read_branch_name_for_storage(&detached_storage)
                    .await
                    .expect("detached HEAD must not error"),
                None
            );
            with_cli_config_overrides(Arc::clone(&overrides), async {
                let expanded = current_cli_config_entries_expanded(
                    LocalIdentityTarget::ExplicitDb(&detached_db_path),
                )
                .await
                .expect("detached HEAD must evaluate onbranch to false");
                assert!(
                    !expanded
                        .iter()
                        .any(|e| e.identity.matches_key("demo.onbranch")),
                    "detached HEAD must not match onbranch:*"
                );
            })
            .await;
        }

        // 6. Detached HEAD in a valid Redb repository cleanly resolves to `Ok(None)`.
        #[cfg(feature = "storage-redb")]
        {
            let detached_redb_storage = tmp.path().join("detached-redb").join(".libra");
            fs::create_dir_all(detached_redb_storage.join("redb")).expect("mkdir redb");
            let manifest = crate::storage::manifest::StorageFormatManifest::new_redb_finalized(1)
                .expect("build redb manifest");
            fs::write(
                detached_redb_storage.join("storage-format.json"),
                serde_json::to_vec(&manifest).expect("serialize manifest"),
            )
            .expect("write manifest");
            let redb_git_path = detached_redb_storage
                .join("redb")
                .join("git.gen-00000001.redb");
            let store = crate::storage::RedbGitStore::create(&redb_git_path)
                .expect("create redb git store");
            let detached_oid =
                git_internal::hash::ObjectHash::from_bytes(&[0x22; 20]).expect("sha1 oid");
            crate::internal::head::Head::update_result_with_store(
                &store,
                crate::internal::head::Head::Detached(detached_oid),
                None,
            )
            .await
            .expect("write detached redb HEAD");
            drop(store);

            assert_eq!(
                read_branch_name_for_storage(&detached_redb_storage)
                    .await
                    .expect("detached Redb HEAD must not error"),
                None
            );
            let redb_probe = detached_redb_storage.join("libra.db");
            with_cli_config_overrides(Arc::clone(&overrides), async {
                let expanded = current_cli_config_entries_expanded(
                    LocalIdentityTarget::ExplicitDb(&redb_probe),
                )
                .await
                .expect("detached Redb HEAD must evaluate onbranch to false");
                assert!(
                    !expanded
                        .iter()
                        .any(|e| e.identity.matches_key("demo.onbranch")),
                    "detached Redb HEAD must not match onbranch:*"
                );
            })
            .await;
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn git_layout_alias_fallback_reads_bare_repo_inline_ini() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Bare Git-layout repo with inline `[alias] aliasedinit = init` (TC-1697 / t0001#5).
        fs::write(tmp.path().join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        fs::create_dir(tmp.path().join("objects")).expect("objects");
        fs::create_dir(tmp.path().join("refs")).expect("refs");
        fs::write(tmp.path().join("config"), "[alias] aliasedinit = init\n").expect("config");

        let sub = tmp.path().join("p");
        fs::create_dir(&sub).expect("mkdir p");
        let _cwd = crate::utils::test::ChangeDirGuard::new(&sub);
        let fake_global = tmp.path().join("no_global.db");
        let fake_system = tmp.path().join("no_system.db");
        let _g = crate::utils::test::ScopedEnvVar::set("LIBRA_CONFIG_GLOBAL_DB", &fake_global);
        let _s = crate::utils::test::ScopedEnvVar::set("LIBRA_CONFIG_SYSTEM_DB", &fake_system);
        let _gc = crate::utils::test::ScopedEnvVar::set(
            "GIT_CONFIG_GLOBAL",
            tmp.path().join("none.gitconfig"),
        );

        let resolved = resolve_alias_value_with_git_fallback("aliasedinit")
            .await
            .expect("resolve alias");
        assert_eq!(resolved.as_deref(), Some("init"));
    }
}

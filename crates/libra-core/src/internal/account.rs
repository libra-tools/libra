//! Website account session storage for `libra login`.
//!
//! This is intentionally separate from `internal::auth`: `auth.token.*` stores
//! host-scoped Git HTTP credentials, while `account.host.*` stores website CLI
//! login sessions returned by `/api/cli/exchange`.

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::internal::{
    scoped_config::{ConfigScope, ScopedConfig},
    vault,
};

const ACCOUNT_SESSION_PREFIX: &str = "account.host.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountSession {
    pub host: String,
    pub username: String,
    pub user_id: String,
    pub github_id: String,
    pub session_token: String,
    pub issued_at: String,
    pub expires_at: String,
}

pub fn storage_key(host: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"libra-account-v1\0");
    hasher.update(host.as_bytes());
    format!("{ACCOUNT_SESSION_PREFIX}{}", hex::encode(hasher.finalize()))
}

pub async fn store_session(session: &AccountSession) -> Result<()> {
    let unseal_key = vault::lazy_init_vault_for_scope("global")
        .await
        .map_err(|_| anyhow!("failed to initialize the global vault key"))?;
    let plaintext =
        serde_json::to_vec(session).context("failed to serialize the account session")?;
    let encrypted = vault::encrypt_token(&unseal_key, &plaintext)
        .map_err(|_| anyhow!("failed to encrypt the account session"))?;
    ScopedConfig::set(
        ConfigScope::Global,
        &storage_key(&session.host),
        &hex::encode(encrypted),
        false,
    )
    .await
    .map_err(|error| anyhow!("failed to persist the account session: {error}"))?;
    repair_global_modes();
    Ok(())
}

pub async fn load_session(host: &str) -> Result<Option<AccountSession>> {
    let entry = match ScopedConfig::get(ConfigScope::Global, &storage_key(host)).await {
        Ok(entry) => entry,
        Err(error) if error.starts_with("NOT_FOUND:") => return Ok(None),
        Err(error) => return Err(anyhow!("failed to read the account session: {error}")),
    };
    let Some(entry) = entry else {
        return Ok(None);
    };
    decrypt_session(&entry.value).await.map(Some)
}

pub async fn remove_session(host: &str) -> Result<bool> {
    let removed = ScopedConfig::unset_all(ConfigScope::Global, &storage_key(host))
        .await
        .map_err(|error| anyhow!("failed to remove the account session: {error}"))?;
    Ok(removed > 0)
}

pub async fn remove_all_sessions() -> Result<usize> {
    let entries =
        match ScopedConfig::get_by_prefix(ConfigScope::Global, ACCOUNT_SESSION_PREFIX).await {
            Ok(entries) => entries,
            Err(error) if error.starts_with("NOT_FOUND:") => return Ok(0),
            Err(error) => return Err(anyhow!("failed to list account sessions: {error}")),
        };
    let mut removed = 0;
    for entry in entries {
        removed += ScopedConfig::unset_all(ConfigScope::Global, &entry.key)
            .await
            .map_err(|error| anyhow!("failed to remove account session: {error}"))?;
    }
    Ok(removed)
}

async fn decrypt_session(cipher_hex: &str) -> Result<AccountSession> {
    let cipher = hex::decode(cipher_hex).context("account session is not valid hex")?;
    let unseal_key = vault::lazy_init_vault_for_scope("global").await?;
    let plaintext = vault::decrypt_token(&unseal_key, &cipher)
        .context("failed to decrypt the account session")?;
    serde_json::from_str(&plaintext).context("failed to parse the account session")
}

fn repair_global_modes() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(config_path) = ConfigScope::Global.get_config_path() {
            let is_standard_name = config_path.file_name().is_some_and(|name| {
                name == crate::storage::CONFIG_SQLITE_FILE_NAME
                    || name == crate::storage::CONFIG_REDB_FILE_NAME
            });
            let target = if is_standard_name
                && let Some(scope_dir) = config_path.parent().filter(|p| !p.as_os_str().is_empty())
            {
                let redb_path = crate::storage::config_redb_path_in_scope_dir(scope_dir);
                let authority = crate::storage::inspect_config_scope_authority(
                    scope_dir,
                    crate::internal::db::schema::DatabaseRole::GlobalConfig,
                );
                let redb_owned = redb_path.exists()
                    || matches!(
                        authority,
                        Ok(crate::storage::ConfigScopeAuthority::Manifest { ref manifest, .. })
                            if manifest.backend == crate::storage::StorageBackendKind::Redb
                    )
                    || matches!(
                        authority,
                        Ok(crate::storage::ConfigScopeAuthority::UnmanifestedRedb { .. })
                    )
                    || crate::storage::is_config_sqlite_tombstone_sentinel(&config_path)
                        .unwrap_or(false);
                if redb_owned { redb_path } else { config_path }
            } else {
                config_path
            };
            if target.exists() {
                let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600));
            }
        }
        // Only the key Libra actually uses: a migrated legacy file is a
        // user-owned backup and is left untouched (ADR-GCX-04).
        if let Some(key_path) = crate::internal::vault::active_global_unseal_key_path()
            && key_path.exists()
        {
            let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

#[cfg(test)]
mod tests {
    use serial_test::serial;
    use tempfile::tempdir;

    use super::*;
    use crate::{internal::config::ConfigKv, utils::test};

    #[tokio::test]
    #[serial(cwd, env)]
    async fn remove_session_deletes_global_session_not_local_key() {
        let repo = tempdir().unwrap();
        test::setup_with_new_libra_in(repo.path()).await;
        let _cwd = test::ChangeDirGuard::new(repo.path());

        let global = tempdir().unwrap();
        let global_db = global.path().join("global.db");
        let _global_config = test::ScopedEnvVar::set("LIBRA_CONFIG_GLOBAL_DB", &global_db);

        let host = "http://localhost:7001";
        let key = storage_key(host);
        ScopedConfig::set(ConfigScope::Global, &key, "global-session", false)
            .await
            .unwrap();
        ConfigKv::set(&key, "local-session", false).await.unwrap();

        assert!(remove_session(host).await.unwrap());

        assert!(
            ScopedConfig::get(ConfigScope::Global, &key)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            ConfigKv::get(&key).await.unwrap().map(|entry| entry.value),
            Some("local-session".to_string())
        );
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn remove_all_sessions_deletes_global_sessions_not_local_keys() {
        let repo = tempdir().unwrap();
        test::setup_with_new_libra_in(repo.path()).await;
        let _cwd = test::ChangeDirGuard::new(repo.path());

        let global = tempdir().unwrap();
        let global_db = global.path().join("global.db");
        let _global_config = test::ScopedEnvVar::set("LIBRA_CONFIG_GLOBAL_DB", &global_db);

        let first_key = storage_key("http://localhost:7001");
        let second_key = storage_key("https://libra.tools");
        ScopedConfig::set(ConfigScope::Global, &first_key, "first", false)
            .await
            .unwrap();
        ScopedConfig::set(ConfigScope::Global, &second_key, "second", false)
            .await
            .unwrap();
        ConfigKv::set(&first_key, "local-first", false)
            .await
            .unwrap();

        assert_eq!(remove_all_sessions().await.unwrap(), 2);

        assert!(
            ScopedConfig::get(ConfigScope::Global, &first_key)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            ScopedConfig::get(ConfigScope::Global, &second_key)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            ConfigKv::get(&first_key)
                .await
                .unwrap()
                .map(|entry| entry.value),
            Some("local-first".to_string())
        );
    }
}

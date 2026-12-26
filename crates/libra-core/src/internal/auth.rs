//! Host-scoped HTTP token auth (lore.md §1.6) — the SINGLE owner API for the
//! `auth.token.*` namespace in the GLOBAL config store.
//!
//! Tokens are AES-256-GCM-encrypted with the global vault unseal key
//! (`<config dir>/libra/vault-unseal-key`, created 0600; a pre-XDG
//! `~/.libra/vault-unseal-key` is copied there once and kept as a backup) and
//! stored as hex ciphertext in the global configuration database
//! (`<config dir>/libra/config.db`) — the row's sanctioned "文件 fallback 加密"; a
//! real OS keyring is the 2.7 follow-up and swaps in behind this module
//! boundary. The plaintext token NEVER appears in logs, errors, JSON, or
//! status output; errors name only host/port.
//!
//! TRUST BOUNDARY (the lore row's client-side contract, STORED tokens only —
//! the interactive 401 prompt remains a process-global fallback): a stored
//! token is attached ONLY to requests whose normalized host:port scope
//! matches, over https (or http to a loopback host, for local dev remotes —
//! note a token stored without an explicit port normalizes to 443 and will
//! NOT match `http://localhost:80`; log in with the explicit port for
//! non-443 loopback remotes). Cross-host requests never see it.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::internal::{
    scoped_config::{ConfigScope, ScopedConfig},
    vault,
};

/// Namespace prefix in the global config store (locked away from `libra
/// config get/set/list/unset` — this module is the only surface).
pub const AUTH_TOKEN_PREFIX: &str = "auth.token.";

/// A normalized host scope: lowercase host + effective port.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostScope {
    pub host: String,
    pub port: u16,
}

impl HostScope {
    /// Parse a user-supplied host argument: bare `host`, `host:port`, or a
    /// full `https://host[:port]` URL. A bare form gets `https://` prepended
    /// BEFORE parsing (Url::parse("host:8443") would read `host` as a
    /// scheme). Requires https (or http to a loopback host); refuses
    /// userinfo, paths, queries, and fragments.
    pub fn parse(input: &str) -> Result<HostScope> {
        let text = input.trim();
        if text.is_empty() {
            bail!("host must not be empty");
        }
        let with_scheme = if text.contains("://") {
            text.to_string()
        } else {
            format!("https://{text}")
        };
        let url = url::Url::parse(&with_scheme).map_err(|error| {
            let redacted = crate::utils::redact::redact_url_credentials(text);
            anyhow!("cannot parse host '{redacted}': {error}")
        })?;
        Self::from_url(&url)
    }

    /// Scope of a request URL (returns None for non-token-eligible schemes).
    ///
    /// A REQUEST url always carries a path, and usually a query — a smart-HTTP
    /// discovery is `https://host/owner/repo.git/info/refs?service=…`. Sharing
    /// `Self::from_url` with [`Self::parse`] therefore rejected every real
    /// request: the stored token was never attached, `libra push` over HTTPS
    /// answered `LBR-AUTH-001` no matter what `libra auth login` had stored,
    /// and the 401 hint that names the host printed the literal `<host>`. The
    /// path/query/fragment refusals belong to the user-supplied HOST argument
    /// only; the scope of a request is its host and port.
    pub fn from_request_url(url: &url::Url) -> Option<HostScope> {
        Self::scope_of(url).ok()
    }

    fn from_url(url: &url::Url) -> Result<HostScope> {
        if url.path() != "/" && !url.path().is_empty() {
            bail!("host must not carry a path");
        }
        if url.query().is_some() || url.fragment().is_some() {
            bail!("host must not carry a query or fragment");
        }
        Self::scope_of(url)
    }

    /// The host and port a token is scoped to, with the checks that hold for
    /// BOTH a host argument and a live request URL: https (or http to a
    /// loopback host), and no credentials embedded in the URL — a URL that
    /// carries its own userinfo is answering for itself, and must not have a
    /// stored token attached on top.
    fn scope_of(url: &url::Url) -> Result<HostScope> {
        let (host, loopback) = match url.host() {
            Some(url::Host::Domain(domain)) => (
                domain.to_ascii_lowercase(),
                domain.eq_ignore_ascii_case("localhost"),
            ),
            Some(url::Host::Ipv4(ip)) => (ip.to_string(), ip.is_loopback()),
            Some(url::Host::Ipv6(ip)) => (format!("[{ip}]"), ip.is_loopback()),
            None => bail!("host is missing"),
        };
        match url.scheme() {
            "https" => {}
            "http" if loopback => {}
            other => bail!("scheme '{other}' is not supported (https only; http for loopback)"),
        }
        if !url.username().is_empty() || url.password().is_some() {
            bail!("host must not carry credentials");
        }
        let port = url
            .port_or_known_default()
            .ok_or_else(|| anyhow!("cannot determine the port"))?;
        Ok(HostScope { host, port })
    }

    pub fn display(&self) -> String {
        if self.port == 443 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn storage_key(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"libra-auth-v1\0https\0");
        hasher.update(self.host.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.port.to_string().as_bytes());
        format!("{AUTH_TOKEN_PREFIX}{}", hex::encode(hasher.finalize()))
    }
}

/// The encrypted-at-rest record (entirely inside the ciphertext).
#[derive(Debug, Serialize, Deserialize)]
struct StoredAuthToken {
    version: u32,
    host: String,
    port: u16,
    username: String,
    token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
    created_at: u64,
}

/// A non-secret status row (`auth status` / list — no token field exists).
#[derive(Debug, Clone, Serialize)]
pub struct TokenStatus {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub created_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    /// `valid` / `expired` / `undecryptable` (vault key rotated) /
    /// `unreadable` (OS-keyring entry missing, locked, or unavailable).
    pub state: String,
    /// Which backend holds the secret (`file` / `keyring`) — additive field.
    pub backend: String,
}

impl TokenStatus {
    pub fn host_display(&self) -> String {
        if self.port == 443 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Outcome of a read on the network hot path.
#[derive(Debug)]
pub enum Lookup {
    Miss,
    /// Ciphertext exists but the unseal key cannot open it (key rotated).
    Undecryptable,
    Expired {
        expires_at: u64,
    },
    Valid {
        username: String,
        token: String,
    },
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// chmod-0600 repair for the secret-bearing global files (Unix; Windows
/// relies on per-user profile ACLs — the service-token precedent).
fn repair_global_modes() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let global_store_path = ConfigScope::Global.get_config_path().map(|path| {
            if let Some(parent) = path.parent() {
                let redb_path = parent.join(crate::storage::config_store::CONFIG_REDB_FILE_NAME);
                if redb_path.exists() {
                    // On Redb global config scopes, `config.db` is an immutable `0400`
                    // legacy-SQLite tombstone and must NEVER be chmodded writable (`0600`).
                    return redb_path;
                }
            }
            path
        });
        for path in [
            global_store_path,
            // Only the key Libra actually uses: a migrated legacy file is a
            // user-owned backup and is left untouched (ADR-GCX-04).
            crate::internal::vault::active_global_unseal_key_path(),
        ]
        .into_iter()
        .flatten()
        {
            if path.exists() {
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
}

/// Marker value stored in a scope's config row when the SECRET lives in the
/// OS keyring (non-secret; enables enumeration — revocation keys the OS
/// entry directly by hash and never depends on it). Deliberately non-hex so
/// a pre-2.7 binary classifies it as undecryptable rather than a token.
const KEYRING_MARKER: &str = "keyring";

/// Which storage backend holds a scope's secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    File,
    Keyring,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::File => "file",
            BackendKind::Keyring => "keyring",
        }
    }
}

/// Resolve `auth.backend` (global config; `file` when unset). `Err` carries
/// the actionable message for the AUTH COMMAND surface; the network hot path
/// must instead degrade (see [`lookup`]).
pub async fn resolve_backend() -> Result<BackendKind> {
    let value = match ScopedConfig::get(ConfigScope::Global, "auth.backend").await {
        Ok(entry) => entry.map(|entry| entry.value.trim().to_ascii_lowercase()),
        Err(error) if error.starts_with("NOT_FOUND:") => None,
        Err(error) => return Err(anyhow!("failed to read auth.backend: {error}")),
    };
    match value.as_deref() {
        None | Some("") | Some("file") => Ok(BackendKind::File),
        Some("keyring") => {
            #[cfg(feature = "keyring")]
            {
                Ok(BackendKind::Keyring)
            }
            #[cfg(not(feature = "keyring"))]
            {
                bail!(
                    "auth.backend=keyring but this build has no keyring support; rebuild with \
                     --features keyring or run: libra config --global auth.backend file"
                )
            }
        }
        Some(other) => bail!("unsupported auth.backend '{other}' (expected 'file' or 'keyring')"),
    }
}

#[cfg(feature = "keyring")]
mod keyring_backend {
    //! OS-keyring storage (lore.md 2.7): service = "libra", account = the
    //! scope's storage-key hash (the hostname-hiding-at-rest property of 1.6
    //! carries over to keyring entry labels); the secret is the same
    //! StoredAuthToken JSON — the OS store IS the cipher. Calls run under
    //! spawn_blocking with a timeout: a hung D-Bus session degrades, never
    //! stalls a clone. Unavailability is cached per process (the hot path
    //! must not re-pay a 5s probe per request).

    use std::collections::HashMap;

    use super::*;

    const SERVICE: &str = "libra";
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    static UNAVAILABLE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

    // Windows Credential Manager caps one credential blob at 2560 bytes.
    // Raw UTF-8 bytes use the entire budget; 2400 leaves headroom and keeps
    // chunked storage deterministic. Existing <=2400-byte secrets stay in the
    // classic single-entry shape for backward compatibility.
    const CHUNK_THRESHOLD: usize = 2400;
    const CHUNK_SIZE: usize = 2400;
    const MAX_CHUNKS: usize = 16;
    const CHUNK_SUFFIX: &str = "#chunk-";
    const CHUNK_MANIFEST_MAGIC: &[u8] = b"libra-keyring-chunks-v1\0";

    trait SecretStore {
        fn get_raw(&self, account: &str) -> std::result::Result<Option<Vec<u8>>, String>;
        fn get_password(&self, account: &str) -> std::result::Result<Option<String>, String>;
        fn set_raw(&self, account: &str, secret: &[u8]) -> std::result::Result<(), String>;
        fn delete(&self, account: &str) -> std::result::Result<bool, String>;
    }

    struct OsSecretStore;

    impl SecretStore for OsSecretStore {
        fn get_raw(&self, account: &str) -> std::result::Result<Option<Vec<u8>>, String> {
            let entry = keyring::Entry::new(SERVICE, account).map_err(|error| error.to_string())?;
            match entry.get_secret() {
                Ok(secret) => Ok(Some(secret)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(error) => Err(error.to_string()),
            }
        }

        fn get_password(&self, account: &str) -> std::result::Result<Option<String>, String> {
            let entry = keyring::Entry::new(SERVICE, account).map_err(|error| error.to_string())?;
            match entry.get_password() {
                Ok(secret) => Ok(Some(secret)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(error) => Err(error.to_string()),
            }
        }

        fn set_raw(&self, account: &str, secret: &[u8]) -> std::result::Result<(), String> {
            let entry = keyring::Entry::new(SERVICE, account).map_err(|error| error.to_string())?;
            entry.set_secret(secret).map_err(|error| error.to_string())
        }

        fn delete(&self, account: &str) -> std::result::Result<bool, String> {
            let entry = keyring::Entry::new(SERVICE, account).map_err(|error| error.to_string())?;
            match entry.delete_credential() {
                Ok(()) => Ok(true),
                Err(keyring::Error::NoEntry) => Ok(false),
                Err(error) => Err(error.to_string()),
            }
        }
    }

    #[derive(Default)]
    struct MemorySecretStore {
        entries: std::sync::Mutex<HashMap<String, Vec<u8>>>,
    }

    impl MemorySecretStore {
        fn get(&self, account: &str) -> Option<Vec<u8>> {
            self.entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .get(account)
                .cloned()
        }

        fn insert(&self, account: String, secret: Vec<u8>) {
            self.entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(account, secret);
        }

        fn remove(&self, account: &str) -> bool {
            self.entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(account)
                .is_some()
        }
    }

    impl SecretStore for MemorySecretStore {
        fn get_raw(&self, account: &str) -> std::result::Result<Option<Vec<u8>>, String> {
            Ok(self.get(account))
        }

        fn get_password(&self, account: &str) -> std::result::Result<Option<String>, String> {
            Ok(self
                .get(account)
                .and_then(|secret| String::from_utf8(secret).ok()))
        }

        fn set_raw(&self, account: &str, secret: &[u8]) -> std::result::Result<(), String> {
            self.insert(account.to_string(), secret.to_vec());
            Ok(())
        }

        fn delete(&self, account: &str) -> std::result::Result<bool, String> {
            Ok(self.remove(account))
        }
    }

    /// In-process mock store for headless tests: honored ONLY in debug
    /// builds (a stray env var must never silently swap a release user's
    /// credential store to volatile memory).
    fn mock_enabled() -> bool {
        cfg!(debug_assertions) && std::env::var_os("LIBRA_AUTH_KEYRING_MOCK").is_some()
    }

    fn mock_store() -> &'static MemorySecretStore {
        static STORE: std::sync::OnceLock<MemorySecretStore> = std::sync::OnceLock::new();
        STORE.get_or_init(Default::default)
    }

    async fn run_blocking<T: Send + 'static>(
        operation: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if let Some(reason) = UNAVAILABLE.get() {
            bail!("OS keyring unavailable: {reason}");
        }
        let outcome = tokio::time::timeout(TIMEOUT, tokio::task::spawn_blocking(operation)).await;
        match outcome {
            Ok(Ok(result)) => result,
            Ok(Err(join)) => bail!("keyring worker failed: {join}"),
            Err(_) => {
                let _ = UNAVAILABLE.set("operation timed out (hung session bus?)".to_string());
                bail!("OS keyring unavailable: operation timed out")
            }
        }
    }

    fn chunk_target(account: &str, index: usize) -> String {
        format!("{account}{CHUNK_SUFFIX}{index}")
    }

    fn encode_chunk_manifest(chunk_count: usize, total_len: usize) -> Vec<u8> {
        let mut manifest = CHUNK_MANIFEST_MAGIC.to_vec();
        manifest.extend_from_slice(format!("{chunk_count}:{total_len}").as_bytes());
        manifest
    }

    fn parse_chunk_manifest(raw: &[u8]) -> Option<(usize, usize)> {
        let payload = std::str::from_utf8(raw.strip_prefix(CHUNK_MANIFEST_MAGIC)?).ok()?;
        let (count_text, total_text) = payload.split_once(':')?;
        let chunk_count = count_text.parse::<usize>().ok()?;
        let total_len = total_text.parse::<usize>().ok()?;
        if chunk_count == 0
            || chunk_count > MAX_CHUNKS
            || total_len <= CHUNK_THRESHOLD
            || total_len > CHUNK_SIZE * MAX_CHUNKS
            || chunk_count != total_len.div_ceil(CHUNK_SIZE)
        {
            return None;
        }
        Some((chunk_count, total_len))
    }

    fn validate_payload(secret: &str) -> std::result::Result<(), String> {
        let max = CHUNK_SIZE * MAX_CHUNKS;
        if secret.len() > max {
            return Err(format!(
                "keyring secret is {} bytes, exceeding the supported {max}-byte chunked limit",
                secret.len()
            ));
        }
        Ok(())
    }

    fn clear_chunk_entries<S: SecretStore>(
        store: &S,
        account: &str,
        start: usize,
    ) -> std::result::Result<(), String> {
        for index in start..MAX_CHUNKS {
            if !store.delete(&chunk_target(account, index))? {
                break;
            }
        }
        Ok(())
    }

    fn store_set<S: SecretStore>(
        store: &S,
        account: &str,
        secret: &str,
    ) -> std::result::Result<(), String> {
        validate_payload(secret)?;
        let bytes = secret.as_bytes();
        if bytes.len() <= CHUNK_THRESHOLD {
            store.set_raw(account, bytes)?;
            clear_chunk_entries(store, account, 0)
        } else {
            let chunks: Vec<&[u8]> = bytes.chunks(CHUNK_SIZE).collect();
            for (index, chunk) in chunks.iter().enumerate() {
                store.set_raw(&chunk_target(account, index), chunk)?;
            }
            store.set_raw(account, &encode_chunk_manifest(chunks.len(), bytes.len()))?;
            clear_chunk_entries(store, account, chunks.len())
        }
    }

    fn store_get<S: SecretStore>(
        store: &S,
        account: &str,
    ) -> std::result::Result<Option<String>, String> {
        let Some(raw) = store.get_raw(account)? else {
            return Ok(None);
        };
        if let Some((chunk_count, total_len)) = parse_chunk_manifest(&raw) {
            let mut combined = Vec::with_capacity(total_len);
            for index in 0..chunk_count {
                let Some(chunk) = store.get_raw(&chunk_target(account, index))? else {
                    return Err(format!(
                        "keyring chunk {index} is missing for a {total_len}-byte secret"
                    ));
                };
                if combined.len().saturating_add(chunk.len()) > total_len {
                    return Err("keyring chunks exceed the manifest length".to_string());
                }
                combined.extend_from_slice(&chunk);
            }
            if combined.len() != total_len {
                return Err(format!(
                    "keyring chunks decode to {} bytes, manifest requires {total_len}",
                    combined.len()
                ));
            }
            return String::from_utf8(combined)
                .map(Some)
                .map_err(|_| "keyring secret chunks are not valid UTF-8".to_string());
        }
        if let Ok(text) = String::from_utf8(raw)
            && !text.contains('\0')
        {
            return Ok(Some(text));
        }
        // Entries written by older versions via `set_password()` are UTF-16LE
        // blobs on Windows. Decode those through the legacy string accessor.
        store.get_password(account)
    }

    fn store_delete<S: SecretStore>(store: &S, account: &str) -> std::result::Result<bool, String> {
        let removed_base = store.delete(account)?;
        let mut removed_chunk = false;
        for index in 0..MAX_CHUNKS {
            if store.delete(&chunk_target(account, index))? {
                removed_chunk = true;
            } else {
                break;
            }
        }
        Ok(removed_base || removed_chunk)
    }

    pub(super) fn validate_secret(secret: &str) -> Result<()> {
        validate_payload(secret).map_err(|error| anyhow!("{error}"))
    }

    pub async fn set(account: String, secret: String) -> Result<()> {
        if mock_enabled() {
            return store_set(mock_store(), &account, &secret)
                .map_err(|error| anyhow!("keyring write failed: {error}"));
        }
        run_blocking(move || {
            store_set(&OsSecretStore, &account, &secret)
                .map_err(|error| anyhow!("keyring write failed: {error}"))
        })
        .await
    }

    pub async fn get(account: String) -> Result<Option<String>> {
        if mock_enabled() {
            return store_get(mock_store(), &account)
                .map_err(|error| anyhow!("keyring read failed: {error}"));
        }
        run_blocking(move || {
            store_get(&OsSecretStore, &account)
                .map_err(|error| anyhow!("keyring read failed: {error}"))
        })
        .await
    }

    pub async fn delete(account: String) -> Result<bool> {
        if mock_enabled() {
            return store_delete(mock_store(), &account)
                .map_err(|error| anyhow!("keyring delete failed: {error}"));
        }
        run_blocking(move || {
            store_delete(&OsSecretStore, &account)
                .map_err(|error| anyhow!("keyring delete failed: {error}"))
        })
        .await
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn chunked_migration_records_round_trip_1500_4096_and_8192_byte_tokens() {
            let store = MemorySecretStore::default();
            for token_len in [1500usize, 4096, 8192] {
                let account = format!("auth.token.scope-{token_len}");
                let token = "t".repeat(token_len);
                let record = StoredAuthToken {
                    version: 1,
                    host: "cache.example".to_string(),
                    port: 443,
                    username: "user".to_string(),
                    token,
                    expires_at: None,
                    created_at: 42,
                };
                let secret = serde_json::to_string(&record).expect("serialize auth record");
                validate_secret(&secret).expect("preflight accepts migration payload");
                store_set(&store, &account, &secret).expect("store keyring secret");
                assert_eq!(
                    store_get(&store, &account).expect("load keyring secret"),
                    Some(secret.clone()),
                    "round-trip failed for a {token_len}-byte token"
                );
                let decoded: StoredAuthToken =
                    serde_json::from_str(&secret).expect("deserialize auth record");
                assert_eq!(decoded.token.len(), token_len);
                if token_len <= CHUNK_THRESHOLD {
                    assert!(store.get(&format!("{account}#chunk-0")).is_none());
                } else {
                    assert!(store.get(&format!("{account}#chunk-0")).is_some());
                }
            }
        }

        #[test]
        fn chunked_overwrite_and_delete_clean_stale_entries() {
            let store = MemorySecretStore::default();
            let large = "a".repeat(4096);
            store_set(&store, "auth.token.scope", &large).expect("write chunked secret");
            assert!(store.get("auth.token.scope#chunk-0").is_some());
            assert!(store.get("auth.token.scope#chunk-1").is_some());

            let small = "b".repeat(1500);
            store_set(&store, "auth.token.scope", &small).expect("overwrite with single entry");
            assert_eq!(
                store_get(&store, "auth.token.scope").expect("read overwritten secret"),
                Some(small)
            );
            assert!(
                store.get("auth.token.scope#chunk-0").is_none(),
                "overwrite must remove stale chunks"
            );

            let large_again = "c".repeat(4096);
            store_set(&store, "auth.token.scope", &large_again)
                .expect("write chunked secret again");
            assert!(store_delete(&store, "auth.token.scope").expect("delete chunked secret"));
            assert!(store.get("auth.token.scope").is_none());
            assert!(store.get("auth.token.scope#chunk-0").is_none());
            assert!(store.get("auth.token.scope#chunk-1").is_none());
        }

        #[test]
        fn legacy_utf16_secret_falls_back_to_password_accessor() {
            struct LegacyStore {
                raw: Vec<u8>,
                password: String,
            }
            impl SecretStore for LegacyStore {
                fn get_raw(&self, _account: &str) -> std::result::Result<Option<Vec<u8>>, String> {
                    Ok(Some(self.raw.clone()))
                }
                fn get_password(
                    &self,
                    _account: &str,
                ) -> std::result::Result<Option<String>, String> {
                    Ok(Some(self.password.clone()))
                }
                fn set_raw(
                    &self,
                    _account: &str,
                    _secret: &[u8],
                ) -> std::result::Result<(), String> {
                    Ok(())
                }
                fn delete(&self, _account: &str) -> std::result::Result<bool, String> {
                    Ok(true)
                }
            }

            let expected = r#"{"version":1,"host":"legacy.example","token":"ok"}"#;
            let raw: Vec<u8> = expected.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let store = LegacyStore {
                raw,
                password: expected.to_string(),
            };
            assert_eq!(
                store_get(&store, "auth.token.legacy").expect("decode legacy UTF-16 entry"),
                Some(expected.to_string())
            );
        }
    }
}

/// Store (upsert) a token for a scope. `expires_at` is unix seconds.
pub async fn store_token(
    scope: &HostScope,
    username: &str,
    token: &str,
    expires_at: Option<u64>,
) -> Result<()> {
    let record = StoredAuthToken {
        version: 1,
        host: scope.host.clone(),
        port: scope.port,
        username: username.to_string(),
        token: token.to_string(),
        expires_at,
        created_at: now_unix(),
    };
    match resolve_backend().await? {
        BackendKind::File => {
            // If this scope previously lived in the OS keyring, the old
            // secret must not survive the overwrite (an orphaned entry is
            // rediscoverable by a later keyring-enabled build).
            let prior = match ScopedConfig::get(ConfigScope::Global, &scope.storage_key()).await {
                Ok(entry) => entry,
                Err(error) if error.starts_with("NOT_FOUND:") => None,
                Err(error) => return Err(anyhow!("failed to read the token record: {error}")),
            };
            if prior.is_some_and(|entry| entry.value == KEYRING_MARKER) {
                #[cfg(feature = "keyring")]
                {
                    keyring_backend::delete(scope.storage_key()).await?;
                }
                #[cfg(not(feature = "keyring"))]
                {
                    bail!(
                        "this scope's token is stored in the OS keyring, which this build \
                         cannot open; rebuild with --features keyring (or remove the entry \
                         via the OS keychain UI) before overwriting it"
                    );
                }
            }
            store_record_file(scope, &record).await
        }
        #[cfg(feature = "keyring")]
        BackendKind::Keyring => {
            let secret =
                serde_json::to_string(&record).context("failed to serialize the auth record")?;
            keyring_backend::set(scope.storage_key(), secret).await?;
            // Non-secret marker row: enables enumeration; a pre-2.7 binary
            // classifies it as undecryptable (non-hex — pinned by test).
            ScopedConfig::set(
                ConfigScope::Global,
                &scope.storage_key(),
                KEYRING_MARKER,
                false,
            )
            .await
            .map_err(|error| anyhow!("failed to persist the keyring marker: {error}"))?;
            repair_global_modes();
            Ok(())
        }
        #[cfg(not(feature = "keyring"))]
        BackendKind::Keyring => unreachable!("resolve_backend refuses keyring without the feature"),
    }
}

/// The 1.6 file backend: vault-encrypted record in the global config store.
async fn encrypt_record(record: &StoredAuthToken) -> Result<String> {
    let unseal_key = vault::lazy_init_vault_for_scope("global")
        .await
        .map_err(|_| anyhow!("failed to initialize the global vault key"))?;
    let plaintext = serde_json::to_vec(record).context("failed to serialize the auth record")?;
    let encrypted = vault::encrypt_token(&unseal_key, &plaintext)
        // The vault error never contains the secret.
        .map_err(|_| anyhow!("failed to encrypt the token"))?;
    Ok(hex::encode(encrypted))
}

/// The 1.6 file backend: vault-encrypted record in the global config store.
async fn store_record_file(scope: &HostScope, record: &StoredAuthToken) -> Result<()> {
    let encrypted = encrypt_record(record).await?;
    // Pre-encrypted hex with secret=false — the credential.rs precedent (the
    // config `encrypted` flag drives the vault door, which this bypasses).
    ScopedConfig::set(ConfigScope::Global, &scope.storage_key(), &encrypted, false)
        .await
        .map_err(|error| anyhow!("failed to persist the token record: {error}"))?;
    repair_global_modes();
    Ok(())
}

async fn read_record(scope: &HostScope) -> Result<Option<Result<StoredAuthToken, ()>>> {
    let entry =
        crate::internal::config::read_global_config_entry_without_creation(&scope.storage_key())
            .await
            .map_err(|error| anyhow!("failed to read the token record: {error}"))?;
    let Some(entry) = entry else {
        return Ok(None);
    };
    if entry.value == KEYRING_MARKER {
        // The secret lives in the OS keyring.
        #[cfg(feature = "keyring")]
        {
            return match keyring_backend::get(scope.storage_key()).await {
                Ok(Some(secret)) => Ok(Some(serde_json::from_str(&secret).map_err(|_| ()))),
                // Missing/locked/down: 'unreadable', reported as a decrypt
                // failure at this layer (list distinguishes the states).
                Ok(None) | Err(_) => Ok(Some(Err(()))),
            };
        }
        #[cfg(not(feature = "keyring"))]
        {
            // A featureless binary cannot open the OS store.
            return Ok(Some(Err(())));
        }
    }
    Ok(Some(decrypt_record(&entry.value).await))
}

async fn decrypt_record(cipher_hex: &str) -> Result<StoredAuthToken, ()> {
    let Ok(cipher) = hex::decode(cipher_hex) else {
        return Err(());
    };
    let Ok(unseal_key) = vault::lazy_init_vault_for_scope("global").await else {
        return Err(());
    };
    let Ok(plaintext) = vault::decrypt_token(&unseal_key, &cipher) else {
        return Err(());
    };
    serde_json::from_str(&plaintext).map_err(|_| ())
}

/// The network-hot-path read: never errors loudly (a broken store must not
/// take down an unauthenticated clone) — degrades to `Miss`.
pub async fn lookup(scope: &HostScope) -> Lookup {
    match read_record(scope).await {
        Ok(None) => Lookup::Miss,
        Ok(Some(Err(()))) => Lookup::Undecryptable,
        Ok(Some(Ok(record))) => match record.expires_at {
            Some(expires_at) if expires_at <= now_unix() => Lookup::Expired { expires_at },
            _ => Lookup::Valid {
                username: record.username,
                token: record.token,
            },
        },
        Err(_) => Lookup::Miss,
    }
}

/// Remove one scope's token (idempotent; works without decryption so revoke
/// survives key rotation). Returns whether something was removed.
pub async fn remove(scope: &HostScope) -> Result<bool> {
    // Revocation must reach BOTH backends (a revoked token that still
    // attaches is a defect). A featureless binary REFUSES to remove a
    // keyring-marked scope — deleting only the marker would leave the OS
    // secret alive and rediscoverable (never report success on a
    // half-revoke). The marker row is deleted AFTER the OS entry.
    let entry = match ScopedConfig::get(ConfigScope::Global, &scope.storage_key()).await {
        Ok(entry) => entry,
        Err(error) if error.starts_with("NOT_FOUND:") => return Ok(false),
        Err(error) => return Err(anyhow!("failed to read the token record: {error}")),
    };
    if entry
        .as_ref()
        .is_some_and(|entry| entry.value == KEYRING_MARKER)
    {
        #[cfg(feature = "keyring")]
        {
            keyring_backend::delete(scope.storage_key()).await?;
        }
        #[cfg(not(feature = "keyring"))]
        {
            bail!(
                "this token is stored in the OS keyring, which this build cannot open; \
                 rebuild with --features keyring (or delete the 'libra' entry via the OS \
                 keychain UI, then retry)"
            );
        }
    }
    let rows = ScopedConfig::unset_all(ConfigScope::Global, &scope.storage_key())
        .await
        .map_err(|error| anyhow!("failed to remove the token record: {error}"))?;
    Ok(rows > 0)
}

/// Remove every stored token. Returns the count.
pub async fn remove_all() -> Result<usize> {
    let entries = match ScopedConfig::list_all(ConfigScope::Global).await {
        Ok(entries) => entries,
        Err(error) if error.starts_with("NOT_FOUND:") => return Ok(0),
        Err(error) => return Err(anyhow!("failed to list the global config store: {error}")),
    };
    // PRE-SCAN (featureless builds): refuse BEFORE deleting anything if any
    // scope is keyring-marked — a partial clear that reports progress while
    // OS secrets stay alive is a half-revoke.
    #[cfg(not(feature = "keyring"))]
    if entries
        .iter()
        .any(|entry| entry.key.starts_with(AUTH_TOKEN_PREFIX) && entry.value == KEYRING_MARKER)
    {
        bail!(
            "at least one token is stored in the OS keyring, which this build cannot open; \
             rebuild with --features keyring to revoke it (nothing was removed)"
        );
    }
    let mut removed = 0usize;
    for entry in entries {
        if !entry.key.starts_with(AUTH_TOKEN_PREFIX) {
            continue;
        }
        #[cfg(feature = "keyring")]
        if entry.value == KEYRING_MARKER {
            keyring_backend::delete(entry.key.clone()).await?;
        }
        removed += ScopedConfig::unset_all(ConfigScope::Global, &entry.key)
            .await
            .map_err(|error| anyhow!("failed to remove a token record: {error}"))?;
    }
    Ok(removed)
}

struct MigrationPlan {
    key: String,
    original_value: String,
    original_encrypted: bool,
    file_value: Option<String>,
    #[cfg(feature = "keyring")]
    keyring_secret: Option<String>,
}

/// Migrate every readable token to `target` (lore.md 2.7): probe target
/// availability first (throwaway probe entry with a FIXED account name that
/// is garbage-collected at start — crash residue converges), validate and
/// prepare every record up front, then read → write target → VERIFY readback →
/// delete source. Any failure rolls completed token moves back, and the final
/// `auth.backend` update is part of the same rollback boundary. Idempotent;
/// a crash mid-scope leaves the token readable from at least one backend
/// (lookup consults the marker/format, not `auth.backend`). Sets
/// `auth.backend` on success. Returns the moved count; never token material.
pub async fn migrate_tokens(target: BackendKind) -> Result<usize> {
    #[cfg(not(feature = "keyring"))]
    if target == BackendKind::Keyring {
        bail!(
            "this build has no keyring support; rebuild with --features keyring or migrate \
             --to file"
        );
    }
    // Target availability probe.
    #[cfg(feature = "keyring")]
    if target == BackendKind::Keyring {
        const PROBE: &str = "auth.token.migrate-probe";
        let _ = keyring_backend::delete(PROBE.to_string()).await; // GC residue
        keyring_backend::set(PROBE.to_string(), "probe".to_string())
            .await
            .context("the OS keyring is not available (probe write failed)")?;
        let read = keyring_backend::get(PROBE.to_string())
            .await
            .context("the OS keyring is not available (probe read failed)")?;
        let _ = keyring_backend::delete(PROBE.to_string()).await;
        if read.as_deref() != Some("probe") {
            bail!("the OS keyring probe did not read back");
        }
    }

    let entries = match ScopedConfig::list_all(ConfigScope::Global).await {
        Ok(entries) => entries,
        Err(error) if error.starts_with("NOT_FOUND:") => Vec::new(),
        Err(error) => return Err(anyhow!("failed to list the global config store: {error}")),
    };

    // PREFLIGHT: read and prepare every token before writing any target row.
    let mut plans = Vec::new();
    for entry in entries {
        if !entry.key.starts_with(AUTH_TOKEN_PREFIX) || entry.key.ends_with("migrate-probe") {
            continue;
        }
        let source_is_keyring = entry.value == KEYRING_MARKER;
        let already_home = matches!(
            (target, source_is_keyring),
            (BackendKind::File, false) | (BackendKind::Keyring, true)
        );
        if already_home {
            continue;
        }
        let record: Option<StoredAuthToken> = if source_is_keyring {
            #[cfg(feature = "keyring")]
            {
                keyring_backend::get(entry.key.clone())
                    .await
                    .ok()
                    .flatten()
                    .and_then(|secret| serde_json::from_str(&secret).ok())
            }
            #[cfg(not(feature = "keyring"))]
            {
                bail!(
                    "a token is stored in the OS keyring, which this build cannot open; \
                     rebuild with --features keyring"
                );
            }
        } else {
            decrypt_record(&entry.value).await.ok()
        };
        let Some(record) = record else {
            continue; // unreadable rows stay put (reported by status)
        };

        let file_value = if target == BackendKind::File {
            Some(encrypt_record(&record).await?)
        } else {
            None
        };
        #[cfg(feature = "keyring")]
        let keyring_secret = if target == BackendKind::Keyring || source_is_keyring {
            let secret =
                serde_json::to_string(&record).context("failed to serialize the auth record")?;
            if target == BackendKind::Keyring {
                keyring_backend::validate_secret(&secret)?;
            }
            Some(secret)
        } else {
            None
        };
        plans.push(MigrationPlan {
            key: entry.key,
            original_value: entry.value,
            original_encrypted: entry.encrypted,
            file_value,
            #[cfg(feature = "keyring")]
            keyring_secret,
        });
    }

    match target {
        BackendKind::File => {
            let mut written: Vec<usize> = Vec::new();
            #[cfg(feature = "keyring")]
            let mut deleted_keyring: Vec<usize> = Vec::new();
            let outcome: Result<()> = async {
                for (index, plan) in plans.iter().enumerate() {
                    let encrypted = plan.file_value.as_deref().ok_or_else(|| {
                        anyhow!(
                            "migration plan for '{}' is missing its encrypted record",
                            plan.key
                        )
                    })?;
                    ScopedConfig::set(ConfigScope::Global, &plan.key, encrypted, false)
                        .await
                        .map_err(|error| {
                            anyhow!("failed to persist migrated token record: {error}")
                        })?;
                    written.push(index);
                    let readback = ScopedConfig::get(ConfigScope::Global, &plan.key)
                        .await
                        .map_err(|error| anyhow!("verify read failed: {error}"))?
                        .map(|row| row.value)
                        .unwrap_or_default();
                    if decrypt_record(&readback).await.is_err() {
                        bail!("migration verify-readback failed; the keyring copy was kept");
                    }
                }
                #[cfg(feature = "keyring")]
                for (index, plan) in plans.iter().enumerate() {
                    // Record the attempt before awaiting so a partially
                    // removed chunk set is restored by the rollback path.
                    deleted_keyring.push(index);
                    keyring_backend::delete(plan.key.clone()).await?;
                }
                ScopedConfig::set(ConfigScope::Global, "auth.backend", target.as_str(), false)
                    .await
                    .map_err(|error| anyhow!("failed to set auth.backend: {error}"))?;
                Ok(())
            }
            .await;

            if let Err(error) = outcome {
                #[cfg(feature = "keyring")]
                for &index in &deleted_keyring {
                    if let Some(secret) = plans[index].keyring_secret.clone() {
                        let _ = keyring_backend::set(plans[index].key.clone(), secret).await;
                    }
                }
                for &index in &written {
                    let plan = &plans[index];
                    let _ = ScopedConfig::set(
                        ConfigScope::Global,
                        &plan.key,
                        &plan.original_value,
                        plan.original_encrypted,
                    )
                    .await;
                }
                return Err(error);
            }
            repair_global_modes();
            Ok(plans.len())
        }
        BackendKind::Keyring => {
            #[cfg(feature = "keyring")]
            {
                let mut written: Vec<String> = Vec::new();
                let mut marked: Vec<usize> = Vec::new();
                let outcome: Result<()> = async {
                    for plan in &plans {
                        let secret = plan.keyring_secret.as_deref().ok_or_else(|| {
                            anyhow!(
                                "migration plan for '{}' is missing its keyring record",
                                plan.key
                            )
                        })?;
                        // Record the attempt before awaiting so a partial
                        // chunk write is cleaned up by the rollback path.
                        written.push(plan.key.clone());
                        keyring_backend::set(plan.key.clone(), secret.to_string()).await?;
                        let read = keyring_backend::get(plan.key.clone()).await?;
                        if read.as_deref() != Some(secret) {
                            bail!("migration verify-readback failed; the file copy was kept");
                        }
                    }
                    for (index, plan) in plans.iter().enumerate() {
                        ScopedConfig::set(ConfigScope::Global, &plan.key, KEYRING_MARKER, false)
                            .await
                            .map_err(|error| {
                                anyhow!("failed to write the keyring marker: {error}")
                            })?;
                        marked.push(index);
                    }
                    ScopedConfig::set(ConfigScope::Global, "auth.backend", target.as_str(), false)
                        .await
                        .map_err(|error| anyhow!("failed to set auth.backend: {error}"))?;
                    Ok(())
                }
                .await;

                if let Err(error) = outcome {
                    for &index in &marked {
                        let plan = &plans[index];
                        let _ = ScopedConfig::set(
                            ConfigScope::Global,
                            &plan.key,
                            &plan.original_value,
                            plan.original_encrypted,
                        )
                        .await;
                    }
                    for key in written {
                        let _ = keyring_backend::delete(key).await;
                    }
                    return Err(error);
                }
                repair_global_modes();
                Ok(plans.len())
            }
            #[cfg(not(feature = "keyring"))]
            {
                bail!(
                    "this build has no keyring support; rebuild with --features keyring or migrate \
                     --to file"
                )
            }
        }
    }
}

/// Status rows for every stored token (undecryptable entries reported, not
/// hidden). No token material is ever included.
pub async fn list() -> Result<Vec<TokenStatus>> {
    let entries = match ScopedConfig::list_all(ConfigScope::Global).await {
        Ok(entries) => entries,
        Err(error) if error.starts_with("NOT_FOUND:") => return Ok(Vec::new()),
        Err(error) => return Err(anyhow!("failed to list the global config store: {error}")),
    };
    let now = now_unix();
    let mut rows = Vec::new();
    for entry in entries {
        if !entry.key.starts_with(AUTH_TOKEN_PREFIX) {
            continue;
        }
        if entry.value == KEYRING_MARKER {
            // Secret lives in the OS keyring.
            #[cfg(feature = "keyring")]
            let loaded: Option<StoredAuthToken> = keyring_backend::get(entry.key.clone())
                .await
                .ok()
                .flatten()
                .and_then(|secret| serde_json::from_str(&secret).ok());
            #[cfg(not(feature = "keyring"))]
            let loaded: Option<StoredAuthToken> = None;
            match loaded {
                Some(record) => {
                    let state = match record.expires_at {
                        Some(expires_at) if expires_at <= now => "expired",
                        _ => "valid",
                    };
                    rows.push(TokenStatus {
                        host: record.host,
                        port: record.port,
                        username: record.username,
                        created_at: record.created_at,
                        expires_at: record.expires_at,
                        state: state.to_string(),
                        backend: "keyring".to_string(),
                    });
                }
                None => rows.push(TokenStatus {
                    // The marker is a hash — no hostname is recoverable.
                    host: "<unreadable>".to_string(),
                    port: 0,
                    username: String::new(),
                    created_at: 0,
                    expires_at: None,
                    state: "unreadable".to_string(),
                    backend: "keyring".to_string(),
                }),
            }
            continue;
        }
        match decrypt_record(&entry.value).await {
            Ok(record) => {
                let state = match record.expires_at {
                    Some(expires_at) if expires_at <= now => "expired",
                    _ => "valid",
                };
                rows.push(TokenStatus {
                    host: record.host,
                    port: record.port,
                    username: record.username,
                    created_at: record.created_at,
                    expires_at: record.expires_at,
                    state: state.to_string(),
                    backend: "file".to_string(),
                });
            }
            Err(()) => rows.push(TokenStatus {
                host: "<undecryptable>".to_string(),
                port: 0,
                username: String::new(),
                created_at: 0,
                expires_at: None,
                state: "undecryptable".to_string(),
                backend: "file".to_string(),
            }),
        }
    }
    rows.sort_by(|a, b| a.host.cmp(&b.host).then(a.port.cmp(&b.port)));
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::internal::config::ConfigKv;

    #[test]
    fn host_scope_parse_matrix() {
        // Bare host, host:port, and full URL all normalize.
        assert_eq!(
            HostScope::parse("Git.Example.COM").unwrap(),
            HostScope {
                host: "git.example.com".to_string(),
                port: 443
            }
        );
        assert_eq!(HostScope::parse("git.example.com:8443").unwrap().port, 8443);
        assert_eq!(
            HostScope::parse("https://git.example.com:8443/")
                .unwrap()
                .port,
            8443
        );
        // Loopback http is allowed; non-loopback http refused.
        assert!(HostScope::parse("http://localhost:8000").is_ok());
        assert!(HostScope::parse("http://127.0.0.1:8000").is_ok());
        assert!(HostScope::parse("http://git.example.com").is_err());
        // Junk refused.
        for bad in [
            "",
            "https://user:pw@host",
            "https://host/path/repo",
            "https://host?q=1",
            "ssh://host",
        ] {
            assert!(HostScope::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn ipv6_loopback_host_scope_round_trips_and_gates_scheme() {
        let parsed = HostScope::parse("http://[::1]:8080").expect("IPv6 loopback HTTP");
        assert_eq!(
            parsed,
            HostScope {
                host: "[::1]".to_string(),
                port: 8080,
            }
        );
        assert_eq!(parsed.display(), "[::1]:8080");
        assert_eq!(
            HostScope::parse(&parsed.display()).expect("display must round-trip"),
            parsed
        );
        assert_eq!(
            HostScope::parse("[::1]:8080").expect("bare bracketed IPv6 host"),
            parsed
        );

        let request =
            url::Url::parse("http://[::1]:8080/repo.git").expect("parse IPv6 request URL");
        let from_request =
            HostScope::from_request_url(&request).expect("IPv6 request must have a scope");
        assert_eq!(from_request, parsed);
        assert_eq!(
            from_request.storage_key(),
            parsed.storage_key(),
            "login/status/logout must address the same stored row"
        );

        assert!(
            HostScope::parse("http://[2001:db8::1]:8080").is_err(),
            "cleartext non-loopback IPv6 must be refused"
        );
        let secure = HostScope::parse("https://[::1]:8443").expect("HTTPS IPv6");
        assert_eq!(secure.display(), "[::1]:8443");
    }

    /// A stored token is worthless if the scope of a live REQUEST cannot be
    /// computed. Smart-HTTP discovery URLs carry a path and a query, which the
    /// host-argument parser refuses by design — sharing that parser meant
    /// `from_request_url` returned `None` for every real request, so
    /// `libra push` over HTTPS failed with `LBR-AUTH-001` however good the
    /// stored token was, and the 401 hint printed a literal `<host>`.
    #[test]
    fn request_url_scope_survives_paths_and_queries() {
        let discovery = url::Url::parse(
            "https://github.com/libra-tools/libra.git/info/refs?service=git-receive-pack",
        )
        .unwrap();
        assert_eq!(
            HostScope::from_request_url(&discovery),
            Some(HostScope {
                host: "github.com".to_string(),
                port: 443,
            })
        );

        // Non-default ports keep their identity: a token stored for
        // `host:8443` must not be attached to `host:443`.
        let alt = url::Url::parse("https://git.example.com:8443/o/r.git/git-upload-pack").unwrap();
        assert_eq!(HostScope::from_request_url(&alt).unwrap().port, 8443);

        // The checks that DO apply to a request survive: cleartext to a
        // non-loopback host, and a URL that carries its own credentials, get
        // no stored token attached.
        for refused in [
            "http://git.example.com/o/r.git/info/refs",
            "https://user:pw@git.example.com/o/r.git/info/refs",
            "ssh://git.example.com/o/r.git",
        ] {
            let url = url::Url::parse(refused).unwrap();
            assert!(
                HostScope::from_request_url(&url).is_none(),
                "{refused} must not resolve to a token scope"
            );
        }

        // Loopback http stays eligible, which is what local dev servers use.
        let local = url::Url::parse("http://127.0.0.1:8000/o/r.git/info/refs").unwrap();
        assert_eq!(HostScope::from_request_url(&local).unwrap().port, 8000);

        // And the host-argument parser still refuses paths and queries.
        assert!(HostScope::parse("https://host/path/repo").is_err());
    }

    #[test]
    fn display_elides_default_port() {
        assert_eq!(
            HostScope::parse("h.example").unwrap().display(),
            "h.example"
        );
        assert_eq!(
            HostScope::parse("h.example:8443").unwrap().display(),
            "h.example:8443"
        );
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    async fn lookup_miss_does_not_create_global_config_database() {
        let fixture = crate::utils::test::ConfigDbFixture::new()
            .expect("create isolated global config fixture");
        assert!(
            !fixture.global_db().exists(),
            "the fixture must start without a global config database"
        );

        let scope = HostScope::parse("https://no-token.example").expect("parse token scope");
        assert!(matches!(lookup(&scope).await, Lookup::Miss));
        assert!(
            !fixture.global_db().exists(),
            "an auth lookup miss must not materialize the global config database"
        );
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    async fn lookup_never_falls_back_to_legacy_when_new_global_path_is_uninspectable() {
        use crate::utils::test::ScopedEnvVar;

        let root = tempfile::tempdir().expect("create global config fixture root");
        let home = root.path().join("home");
        let xdg = root.path().join("xdg");
        let legacy = home.join(".libra").join("config.db");
        std::fs::create_dir_all(legacy.parent().expect("legacy config parent"))
            .expect("create legacy config parent");

        let legacy_conn = crate::internal::db::create_database(
            legacy.to_str().expect("legacy config path is UTF-8"),
        )
        .await
        .expect("create legacy config database");
        let scope =
            HostScope::parse("https://stale-legacy-token.example").expect("parse token scope");
        ConfigKv::set_with_conn(&legacy_conn, &scope.storage_key(), KEYRING_MARKER, false)
            .await
            .expect("seed stale legacy auth marker");
        drop(legacy_conn);

        std::fs::create_dir_all(&xdg).expect("create XDG root");
        // A non-directory at the XDG layout's `libra` component makes the
        // final `config.db` lookup fail with metadata I/O rather than prove
        // that the new store is absent. `Path::exists()` used to collapse
        // that error to false and attach the stale legacy credential.
        std::fs::write(xdg.join("libra"), b"not a directory")
            .expect("make XDG config component uninspectable");

        let _override = ScopedEnvVar::unset("LIBRA_CONFIG_GLOBAL_DB");
        let _home = ScopedEnvVar::set("HOME", &home);
        let _profile = ScopedEnvVar::set("USERPROFILE", &home);
        let _xdg = ScopedEnvVar::set("XDG_CONFIG_HOME", &xdg);

        assert!(
            matches!(lookup(&scope).await, Lookup::Miss),
            "an uninspectable new global store must not fall back to the stale legacy token"
        );
    }
}

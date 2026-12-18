//! Git-compatible transport protocol allow-policy evaluation (`ext::` and
//! lazy fail-closed config cascade, ADR-I1048-01).
//!
//! Evaluation order mirrors Git's `transport.c:1095-1199`:
//! 1. If `GIT_ALLOW_PROTOCOL` is present (even when empty), it is authoritative
//!    and no `protocol.*` configuration keys are read.
//! 2. Otherwise read `protocol.<name>.allow` via the fail-closed
//!    `local -> global -> system` cascade.
//! 3. Only if the specific key is absent, read `protocol.allow`.
//! 4. Only if both keys are absent, fall back to the built-in default
//!    (`never` for `ext`, `always` for `http`/`https`/`git`/`ssh`/`file`,
//!    `user` for other protocols).
//! 5. Parse only the selected value (`always`/`never`/`user`, ASCII
//!    case-insensitive); only when the selected policy is `user` is
//!    `GIT_PROTOCOL_FROM_USER` inspected (defaulting to allowed when unset).

use std::{fmt, future::Future};

use libra_core::internal::config::{
    LocalIdentityTarget, ProtocolPolicyConfigSources, parse_git_config_bool,
    read_protocol_policy_config_value_strict,
    read_protocol_policy_config_value_strict_from_sources,
};

/// Return `true` when `spec` uses Git's `ext::` external transport prefix.
pub fn is_ext_spec(spec: &str) -> bool {
    spec.starts_with("ext::")
}

/// Final allow/deny outcome for a transport protocol policy check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolPolicyDecision {
    Allow,
    Deny,
}

/// Explicit environment inputs for [`evaluate_protocol_policy`] so callers and
/// tests never need to mutate process environment variables.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProtocolPolicyEnv<'a> {
    pub allow_protocol: Option<&'a str>,
    pub protocol_from_user: Option<&'a str>,
}

/// Failure during transport protocol policy evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolPolicyError {
    /// Selected `protocol.<name>.allow` or `protocol.allow` value is not one
    /// of `always`, `never`, or `user`.
    InvalidPolicyValue { key: String, value: String },
    /// `GIT_PROTOCOL_FROM_USER` is set to a value that is not a valid Git
    /// boolean while evaluating a `user` policy.
    InvalidFromUserBool { value: String },
    /// Fail-closed configuration read/decryption/schema error on an unshadowed
    /// scope.
    ConfigRead { key: String, detail: String },
}

impl fmt::Display for ProtocolPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPolicyValue { key, value } => write!(
                f,
                "invalid protocol policy value '{value}' for '{key}': expected 'always', 'never', or 'user'"
            ),
            Self::InvalidFromUserBool { value } => {
                write!(f, "invalid GIT_PROTOCOL_FROM_USER boolean value '{value}'")
            }
            Self::ConfigRead { key, detail } => {
                write!(f, "failed to read protocol policy config '{key}': {detail}")
            }
        }
    }
}

impl std::error::Error for ProtocolPolicyError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedPolicy {
    Always,
    Never,
    User,
}

fn builtin_default_policy(protocol: &str) -> ParsedPolicy {
    match protocol {
        "ext" => ParsedPolicy::Never,
        "http" | "https" | "git" | "ssh" | "file" => ParsedPolicy::Always,
        _ => ParsedPolicy::User,
    }
}

fn parse_policy_value(key: &str, raw: &str) -> Result<ParsedPolicy, ProtocolPolicyError> {
    if raw.eq_ignore_ascii_case("always") {
        Ok(ParsedPolicy::Always)
    } else if raw.eq_ignore_ascii_case("never") {
        Ok(ParsedPolicy::Never)
    } else if raw.eq_ignore_ascii_case("user") {
        Ok(ParsedPolicy::User)
    } else {
        Err(ProtocolPolicyError::InvalidPolicyValue {
            key: key.to_string(),
            value: raw.to_string(),
        })
    }
}

/// Lazily evaluate Git's transport protocol allow policy for `protocol` using
/// explicit environment inputs and a caller-supplied fail-closed config reader.
pub async fn evaluate_protocol_policy<F, Fut>(
    protocol: &str,
    env: ProtocolPolicyEnv<'_>,
    mut read_config: F,
) -> Result<ProtocolPolicyDecision, ProtocolPolicyError>
where
    F: FnMut(&str) -> Fut,
    Fut: Future<Output = Result<Option<String>, String>>,
{
    if let Some(allow_list) = env.allow_protocol {
        let allowed = allow_list
            .split(':')
            .any(|entry| !entry.is_empty() && entry == protocol);
        return Ok(if allowed {
            ProtocolPolicyDecision::Allow
        } else {
            ProtocolPolicyDecision::Deny
        });
    }

    let specific_key = format!("protocol.{protocol}.allow");
    let selected = match read_config(&specific_key).await {
        Ok(Some(value)) => Some((specific_key, value)),
        Ok(None) => {
            let general_key = "protocol.allow".to_string();
            match read_config(&general_key).await {
                Ok(Some(value)) => Some((general_key, value)),
                Ok(None) => None,
                Err(detail) => {
                    return Err(ProtocolPolicyError::ConfigRead {
                        key: general_key,
                        detail,
                    });
                }
            }
        }
        Err(detail) => {
            return Err(ProtocolPolicyError::ConfigRead {
                key: specific_key,
                detail,
            });
        }
    };

    let policy = match selected {
        Some((key, raw_value)) => parse_policy_value(&key, &raw_value)?,
        None => builtin_default_policy(protocol),
    };

    match policy {
        ParsedPolicy::Always => Ok(ProtocolPolicyDecision::Allow),
        ParsedPolicy::Never => Ok(ProtocolPolicyDecision::Deny),
        ParsedPolicy::User => match env.protocol_from_user {
            None => Ok(ProtocolPolicyDecision::Allow),
            Some(raw) => match parse_git_config_bool(raw) {
                Some(true) => Ok(ProtocolPolicyDecision::Allow),
                Some(false) => Ok(ProtocolPolicyDecision::Deny),
                None => Err(ProtocolPolicyError::InvalidFromUserBool {
                    value: raw.to_string(),
                }),
            },
        },
    }
}

/// Evaluate `ext` protocol policy against explicit config database sources
/// using the fail-closed `local -> global -> system` cascade.
pub async fn evaluate_ext_policy_with_sources(
    env: ProtocolPolicyEnv<'_>,
    sources: ProtocolPolicyConfigSources<'_>,
) -> Result<ProtocolPolicyDecision, ProtocolPolicyError> {
    evaluate_protocol_policy("ext", env, |key| {
        let key_owned = key.to_string();
        async move {
            read_protocol_policy_config_value_strict_from_sources(sources, &key_owned)
                .await
                .map_err(|err| format!("{err:#}"))
        }
    })
    .await
}

/// Evaluate `ext` protocol policy against the current process environment and
/// fail-closed `local -> global -> system` config cascade.
pub async fn evaluate_ext_policy(
    local_target: LocalIdentityTarget<'_>,
) -> Result<ProtocolPolicyDecision, ProtocolPolicyError> {
    let allow_protocol = std::env::var("GIT_ALLOW_PROTOCOL").ok();
    let protocol_from_user = std::env::var("GIT_PROTOCOL_FROM_USER").ok();
    let env = ProtocolPolicyEnv {
        allow_protocol: allow_protocol.as_deref(),
        protocol_from_user: protocol_from_user.as_deref(),
    };
    evaluate_protocol_policy("ext", env, |key| {
        let key_owned = key.to_string();
        async move {
            read_protocol_policy_config_value_strict(local_target, &key_owned)
                .await
                .map_err(|err| format!("{err:#}"))
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use libra_core::internal::{
        config::{ConfigKv, LocalIdentityTarget, ProtocolPolicyConfigSources},
        db::{DatabaseRole, create_database_for_role},
    };

    use super::{
        ProtocolPolicyDecision, ProtocolPolicyEnv, ProtocolPolicyError,
        evaluate_ext_policy_with_sources, evaluate_protocol_policy,
    };

    async fn seed_scoped_config(path: &Path, role: DatabaseRole, entries: &[(&str, &str)]) {
        let db = create_database_for_role(path.to_str().expect("utf8 db path"), role)
            .await
            .expect("create scoped config database");
        for (key, value) in entries {
            ConfigKv::add_with_conn(&db, key, value, false)
                .await
                .expect("seed config entry");
        }
        db.close().await.expect("close scoped config database");
    }

    #[tokio::test]
    async fn empty_allowlist_denies() {
        let mut config_reads = 0usize;
        let decision = evaluate_protocol_policy(
            "ext",
            ProtocolPolicyEnv {
                allow_protocol: Some(""),
                protocol_from_user: None,
            },
            |_key| {
                config_reads += 1;
                async { Ok(Some("always".to_string())) }
            },
        )
        .await
        .expect("empty allowlist must return Deny without error");

        assert_eq!(decision, ProtocolPolicyDecision::Deny);
        assert_eq!(
            config_reads, 0,
            "present GIT_ALLOW_PROTOCOL must short-circuit before reading config"
        );
    }

    #[tokio::test]
    async fn environment_list_is_exclusive() {
        let mut config_reads = 0usize;
        let decision = evaluate_protocol_policy(
            "ext",
            ProtocolPolicyEnv {
                allow_protocol: Some("https:ext:ssh"),
                protocol_from_user: Some("not-a-bool"),
            },
            |_key| {
                config_reads += 1;
                async { Ok(Some("bogus-invalid-policy".to_string())) }
            },
        )
        .await
        .expect("GIT_ALLOW_PROTOCOL containing ext must allow despite shadowed invalid config");

        assert_eq!(decision, ProtocolPolicyDecision::Allow);
        assert_eq!(
            config_reads, 0,
            "shadowed protocol.ext.allow must never be read when GIT_ALLOW_PROTOCOL is set"
        );
    }

    #[tokio::test]
    async fn specific_policy_precedes_general_policy() {
        let mut queried_keys = Vec::new();
        let decision = evaluate_protocol_policy("ext", ProtocolPolicyEnv::default(), |key| {
            queried_keys.push(key.to_string());
            let response = match key {
                "protocol.ext.allow" => Ok(Some("never".to_string())),
                "protocol.allow" => Ok(Some("bogus-shadowed".to_string())),
                other => panic!("unexpected config key lookup: {other}"),
            };
            async move { response }
        })
        .await
        .expect("protocol.ext.allow=never must win without reading shadowed protocol.allow");

        assert_eq!(decision, ProtocolPolicyDecision::Deny);
        assert_eq!(queried_keys, vec!["protocol.ext.allow".to_string()]);
    }

    #[tokio::test]
    async fn missing_keys_default_never() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing_local = tmp.path().join("missing-local.db");
        let missing_global = tmp.path().join("missing-global.db");
        let missing_system = tmp.path().join("missing-system.db");

        let decision = evaluate_ext_policy_with_sources(
            ProtocolPolicyEnv::default(),
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::ExplicitDb(&missing_local),
                global: Some(&missing_global),
                system: Some(&missing_system),
            },
        )
        .await
        .expect("missing config keys must fall back cleanly to built-in default");

        assert_eq!(decision, ProtocolPolicyDecision::Deny);
    }

    #[tokio::test]
    async fn local_global_system_cascade() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let local_db = tmp.path().join("local.db");
        let global_db = tmp.path().join("global.db");
        let system_db = tmp.path().join("system.db");

        seed_scoped_config(
            &system_db,
            DatabaseRole::SystemConfig,
            &[("protocol.ext.allow", "never")],
        )
        .await;
        seed_scoped_config(
            &global_db,
            DatabaseRole::GlobalConfig,
            &[("protocol.ext.allow", "never")],
        )
        .await;
        seed_scoped_config(
            &local_db,
            DatabaseRole::Repository,
            &[("protocol.ext.allow", "always")],
        )
        .await;

        // Local overrides global and system.
        let local_wins = evaluate_ext_policy_with_sources(
            ProtocolPolicyEnv::default(),
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::ExplicitDb(&local_db),
                global: Some(&global_db),
                system: Some(&system_db),
            },
        )
        .await
        .expect("local -> global -> system cascade should succeed");
        assert_eq!(local_wins, ProtocolPolicyDecision::Allow);

        // When local is absent, global overrides system.
        let global_wins = evaluate_ext_policy_with_sources(
            ProtocolPolicyEnv::default(),
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::None,
                global: Some(&global_db),
                system: Some(&system_db),
            },
        )
        .await
        .expect("global -> system cascade should succeed");
        assert_eq!(global_wins, ProtocolPolicyDecision::Deny);

        // When local and global are absent, system value applies.
        let system_only = tmp.path().join("system-allow.db");
        seed_scoped_config(
            &system_only,
            DatabaseRole::SystemConfig,
            &[("protocol.ext.allow", "always")],
        )
        .await;
        let system_wins = evaluate_ext_policy_with_sources(
            ProtocolPolicyEnv::default(),
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::None,
                global: None,
                system: Some(&system_only),
            },
        )
        .await
        .expect("system scope fallback should succeed");
        assert_eq!(system_wins, ProtocolPolicyDecision::Allow);
    }

    #[tokio::test]
    async fn user_policy_from_user_default() {
        let decision = evaluate_protocol_policy(
            "ext",
            ProtocolPolicyEnv {
                allow_protocol: None,
                protocol_from_user: None,
            },
            |key| {
                let response = match key {
                    "protocol.ext.allow" => Ok(Some("user".to_string())),
                    _ => Ok(None),
                };
                async move { response }
            },
        )
        .await
        .expect("user policy with unset GIT_PROTOCOL_FROM_USER must allow by default");

        assert_eq!(decision, ProtocolPolicyDecision::Allow);
    }

    #[tokio::test]
    async fn invalid_selected_policy_errors() {
        let err = evaluate_protocol_policy("ext", ProtocolPolicyEnv::default(), |key| {
            let response = match key {
                "protocol.ext.allow" => Ok(Some("sometimes".to_string())),
                _ => Ok(None),
            };
            async move { response }
        })
        .await
        .expect_err("invalid selected policy value must fail");

        assert_eq!(
            err,
            ProtocolPolicyError::InvalidPolicyValue {
                key: "protocol.ext.allow".to_string(),
                value: "sometimes".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn strict_reader_failure_propagates() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing_local = tmp.path().join("missing-local.db");
        let missing_global = tmp.path().join("missing-global.db");
        let corrupt_system = tmp.path().join("corrupt-system.db");
        std::fs::write(&corrupt_system, b"not a sqlite database").expect("write corrupt system db");

        let err = evaluate_ext_policy_with_sources(
            ProtocolPolicyEnv::default(),
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::ExplicitDb(&missing_local),
                global: Some(&missing_global),
                system: Some(&corrupt_system),
            },
        )
        .await
        .expect_err("unreadable unshadowed system config must fail closed");

        match err {
            ProtocolPolicyError::ConfigRead { key, detail } => {
                assert_eq!(key, "protocol.ext.allow");
                assert!(
                    !detail.is_empty(),
                    "config read error detail must be non-empty"
                );
            }
            other => panic!("expected ConfigRead error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn decrypt_failure_propagates() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let encrypted_local = tmp.path().join("encrypted-local.db");
        let missing_global = tmp.path().join("missing-global.db");
        let missing_system = tmp.path().join("missing-system.db");

        // Seed an encrypted entry in local scope without a matching vault key so
        // decryption fails closed instead of falling back or swallowing the error.
        let local_db = create_database_for_role(
            encrypted_local.to_str().expect("utf8 db path"),
            DatabaseRole::Repository,
        )
        .await
        .expect("create local db");
        ConfigKv::add_with_conn(&local_db, "protocol.ext.allow", "deadbeef", true)
            .await
            .expect("seed encrypted local entry");
        local_db.close().await.expect("close local db");

        let local_err = evaluate_ext_policy_with_sources(
            ProtocolPolicyEnv::default(),
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::ExplicitDb(&encrypted_local),
                global: Some(&missing_global),
                system: Some(&missing_system),
            },
        )
        .await
        .expect_err("encrypted local entry without vault key must fail closed");

        match local_err {
            ProtocolPolicyError::ConfigRead { key, detail } => {
                assert_eq!(key, "protocol.ext.allow");
                assert!(
                    detail.to_ascii_lowercase().contains("decrypt"),
                    "expected decryption error detail, got: {detail}"
                );
            }
            other => panic!("expected ConfigRead error for local decrypt failure, got: {other:?}"),
        }

        // Also verify unshadowed system-scope decryption failures are propagated
        // (unlike `read_cascaded_config_value_strict`, which skips system errors).
        let encrypted_system = tmp.path().join("encrypted-system.db");
        let system_db = create_database_for_role(
            encrypted_system.to_str().expect("utf8 db path"),
            DatabaseRole::SystemConfig,
        )
        .await
        .expect("create system db");
        ConfigKv::add_with_conn(&system_db, "protocol.ext.allow", "deadbeef", true)
            .await
            .expect("seed encrypted system entry");
        system_db.close().await.expect("close system db");

        let sys_err = evaluate_ext_policy_with_sources(
            ProtocolPolicyEnv::default(),
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::None,
                global: Some(&missing_global),
                system: Some(&encrypted_system),
            },
        )
        .await
        .expect_err("encrypted system entry must fail closed");

        match sys_err {
            ProtocolPolicyError::ConfigRead { key, detail } => {
                assert_eq!(key, "protocol.ext.allow");
                assert!(
                    detail.to_ascii_lowercase().contains("encrypted"),
                    "expected encrypted system config error detail, got: {detail}"
                );
            }
            other => panic!("expected ConfigRead error for system decrypt failure, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn schema_failure_propagates() {
        use sea_orm::{ConnectionTrait as _, Statement};

        let tmp = tempfile::tempdir().expect("tempdir");
        let future_global = tmp.path().join("future-global.db");
        let missing_system = tmp.path().join("missing-system.db");

        let global_db = create_database_for_role(
            future_global.to_str().expect("utf8 db path"),
            DatabaseRole::GlobalConfig,
        )
        .await
        .expect("create global config db");
        let backend = global_db.get_database_backend();
        global_db
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO configuration_schema_versions (version, name, applied_at) VALUES (?, ?, ?)",
                [
                    999_999_999i64.into(),
                    "test_incompatible_future_schema".into(),
                    "2026-12-01T00:00:00Z".into(),
                ],
            ))
            .await
            .expect("insert future configuration schema version");
        global_db.close().await.expect("close global config db");

        let err = evaluate_ext_policy_with_sources(
            ProtocolPolicyEnv::default(),
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::None,
                global: Some(&future_global),
                system: Some(&missing_system),
            },
        )
        .await
        .expect_err("incompatible future global schema must fail closed");

        match err {
            ProtocolPolicyError::ConfigRead { key, detail } => {
                assert_eq!(key, "protocol.ext.allow");
                assert!(
                    detail.contains("newer") || detail.contains("schema"),
                    "expected incompatible schema error detail, got: {detail}"
                );
            }
            other => panic!("expected ConfigRead error for incompatible schema, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn policy_value_case_insensitive() {
        let lower = evaluate_protocol_policy("ext", ProtocolPolicyEnv::default(), |key| {
            let response = match key {
                "protocol.ext.allow" => Ok(Some("always".to_string())),
                _ => Ok(None),
            };
            async move { response }
        })
        .await
        .expect("lowercase always must succeed");

        let upper = evaluate_protocol_policy("ext", ProtocolPolicyEnv::default(), |key| {
            let response = match key {
                "protocol.ext.allow" => Ok(Some("ALWAYS".to_string())),
                _ => Ok(None),
            };
            async move { response }
        })
        .await
        .expect("uppercase ALWAYS must succeed");

        assert_eq!(upper, ProtocolPolicyDecision::Allow);
        assert_eq!(upper, lower);
    }

    #[tokio::test]
    async fn user_false_denies() {
        let decision = evaluate_protocol_policy(
            "ext",
            ProtocolPolicyEnv {
                allow_protocol: None,
                protocol_from_user: Some("0"),
            },
            |key| {
                let response = match key {
                    "protocol.ext.allow" => Ok(Some("user".to_string())),
                    _ => Ok(None),
                };
                async move { response }
            },
        )
        .await
        .expect("user policy with GIT_PROTOCOL_FROM_USER=0 must evaluate cleanly");

        assert_eq!(decision, ProtocolPolicyDecision::Deny);
    }

    #[tokio::test]
    async fn general_policy_used_when_specific_missing() {
        // 1. Direct evaluation: when `protocol.ext.allow` is absent,
        // `protocol.allow` supplies the decision for always / never / user.
        let mut queried_keys = Vec::new();
        let allow_decision = evaluate_protocol_policy("ext", ProtocolPolicyEnv::default(), |key| {
            queried_keys.push(key.to_string());
            let response = match key {
                "protocol.ext.allow" => Ok(None),
                "protocol.allow" => Ok(Some("always".to_string())),
                other => panic!("unexpected config key lookup: {other}"),
            };
            async move { response }
        })
        .await
        .expect("protocol.allow=always must allow ext when protocol.ext.allow is absent");
        assert_eq!(allow_decision, ProtocolPolicyDecision::Allow);
        assert_eq!(
            queried_keys,
            vec![
                "protocol.ext.allow".to_string(),
                "protocol.allow".to_string()
            ]
        );

        let deny_decision = evaluate_protocol_policy("ext", ProtocolPolicyEnv::default(), |key| {
            let response = match key {
                "protocol.ext.allow" => Ok(None),
                "protocol.allow" => Ok(Some("never".to_string())),
                other => panic!("unexpected config key lookup: {other}"),
            };
            async move { response }
        })
        .await
        .expect("protocol.allow=never must deny ext when protocol.ext.allow is absent");
        assert_eq!(deny_decision, ProtocolPolicyDecision::Deny);

        let user_allow = evaluate_protocol_policy("ext", ProtocolPolicyEnv::default(), |key| {
            let response = match key {
                "protocol.ext.allow" => Ok(None),
                "protocol.allow" => Ok(Some("user".to_string())),
                other => panic!("unexpected config key lookup: {other}"),
            };
            async move { response }
        })
        .await
        .expect("protocol.allow=user with unset GIT_PROTOCOL_FROM_USER must allow");
        assert_eq!(user_allow, ProtocolPolicyDecision::Allow);

        let user_deny = evaluate_protocol_policy(
            "ext",
            ProtocolPolicyEnv {
                allow_protocol: None,
                protocol_from_user: Some("0"),
            },
            |key| {
                let response = match key {
                    "protocol.ext.allow" => Ok(None),
                    "protocol.allow" => Ok(Some("user".to_string())),
                    other => panic!("unexpected config key lookup: {other}"),
                };
                async move { response }
            },
        )
        .await
        .expect("protocol.allow=user with GIT_PROTOCOL_FROM_USER=0 must deny");
        assert_eq!(user_deny, ProtocolPolicyDecision::Deny);

        // 2. Real scoped config cascade: `protocol.allow=always` takes effect
        // when `protocol.ext.allow` is absent across all scopes, and a specific
        // `protocol.ext.allow=never` in global scope still overrides a general
        // `protocol.allow=always` in local scope.
        let tmp = tempfile::tempdir().expect("tempdir");
        let local_db = tmp.path().join("local-general.db");
        let global_db = tmp.path().join("global-empty.db");
        let system_db = tmp.path().join("system-empty.db");

        seed_scoped_config(
            &local_db,
            DatabaseRole::Repository,
            &[("protocol.allow", "always")],
        )
        .await;
        seed_scoped_config(&global_db, DatabaseRole::GlobalConfig, &[]).await;
        seed_scoped_config(&system_db, DatabaseRole::SystemConfig, &[]).await;

        let cascaded_general = evaluate_ext_policy_with_sources(
            ProtocolPolicyEnv::default(),
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::ExplicitDb(&local_db),
                global: Some(&global_db),
                system: Some(&system_db),
            },
        )
        .await
        .expect("cascaded protocol.allow=always must allow ext");
        assert_eq!(cascaded_general, ProtocolPolicyDecision::Allow);

        let global_specific_deny = tmp.path().join("global-specific-deny.db");
        seed_scoped_config(
            &global_specific_deny,
            DatabaseRole::GlobalConfig,
            &[("protocol.ext.allow", "never")],
        )
        .await;

        let specific_still_wins = evaluate_ext_policy_with_sources(
            ProtocolPolicyEnv::default(),
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::ExplicitDb(&local_db),
                global: Some(&global_specific_deny),
                system: Some(&system_db),
            },
        )
        .await
        .expect("specific protocol.ext.allow must still precede general protocol.allow");
        assert_eq!(specific_still_wins, ProtocolPolicyDecision::Deny);
    }
}

//! `tests/compat/keyring_feature_gate_guard.rs` — pins lore.md 2.7's gating:
//! the `keyring` feature stays out of `default` (dev/CI default builds carry
//! no D-Bus machinery), the dep stays optional, and the backend module plus
//! its use-sites stay behind `#[cfg(feature = "keyring")]`. (Release builds
//! opt in explicitly — see .github/workflows/release.yml.)

use std::fs;

#[test]
fn keyring_feature_stays_out_of_default() {
    let root_raw = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .expect("read Cargo.toml");
    let core_raw = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/crates/libra-core/Cargo.toml"
    ))
    .expect("read crates/libra-core/Cargo.toml");
    for (manifest_name, raw) in [
        ("Cargo.toml", root_raw.as_str()),
        ("crates/libra-core/Cargo.toml", core_raw.as_str()),
    ] {
        let manifest: toml::Value =
            toml::from_str(raw).unwrap_or_else(|err| panic!("parse {manifest_name}: {err}"));
        if let Some(default_features) = manifest
            .get("features")
            .and_then(|v| v.get("default"))
            .and_then(toml::Value::as_array)
        {
            assert!(
                !default_features
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .any(|feat| feat == "keyring"),
                "{manifest_name} [features].default must never include keyring: \
                 {default_features:?}"
            );
        } else if manifest_name == "Cargo.toml" {
            panic!("Cargo.toml must declare [features].default");
        }
        let dep = manifest
            .get("dependencies")
            .and_then(|v| v.get("keyring"))
            .and_then(toml::Value::as_table)
            .unwrap_or_else(|| panic!("{manifest_name} must declare [dependencies].keyring"));
        assert_eq!(
            dep.get("optional").and_then(toml::Value::as_bool),
            Some(true),
            "{manifest_name} keyring dep must stay optional: {dep:?}"
        );
        assert_eq!(
            dep.get("default-features").and_then(toml::Value::as_bool),
            Some(false),
            "{manifest_name} keyring dep must disable default features explicitly: {dep:?}"
        );
        let features: Vec<&str> = dep
            .get("features")
            .and_then(toml::Value::as_array)
            .map(|items| items.iter().filter_map(toml::Value::as_str).collect())
            .unwrap_or_default();
        assert!(
            features.contains(&"v1")
                && !features.contains(&"cli")
                && !features.contains(&"dbus-secret-service-keyring-store"),
            "{manifest_name} Linux secret-service must use keyring v1 pure-Rust zbus \
             (no cli or unvendored libdbus store): {dep:?}"
        );
    }
    let lock = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock"))
        .expect("read Cargo.lock");
    assert!(
        !lock.contains("name = \"libdbus-sys\""),
        "Cargo.lock must not pull in libdbus-sys (runtime libdbus dylib dependency)"
    );
}

#[test]
fn keyring_use_sites_stay_cfg_gated() {
    let auth_rs = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/crates/libra-core/src/internal/auth.rs"
    ))
    .expect("read auth.rs");
    assert!(
        auth_rs.contains("#[cfg(feature = \"keyring\")]\nmod keyring_backend {"),
        "the keyring backend module must stay feature-gated"
    );
}

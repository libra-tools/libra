//! `tests/compat/fastcdc_feature_gate_guard.rs` — pins lore.md §6's hard
//! constraint (lore.md §4.0 "feature gating 必须严格", `:320` as of
//! 2026-08-27): the `fastcdc` FastCDC
//! media-chunking feature must NEVER leak into the default binary. Textual
//! guards (always run, DEFAULT features): the feature stays out of `default`,
//! enables only the optional `fastcdc` crate (`dep:fastcdc`, not in default),
//! and every media use-site stays behind `#[cfg(feature = "fastcdc")]`.

use std::fs;

#[test]
fn fastcdc_feature_stays_out_of_default() {
    let cargo_raw = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .expect("read Cargo.toml");
    let cargo: toml::Value = toml::from_str(&cargo_raw).expect("parse Cargo.toml");
    let default_features = cargo
        .get("features")
        .and_then(|v| v.get("default"))
        .and_then(toml::Value::as_array)
        .expect("[features].default array in Cargo.toml");
    assert!(
        !default_features
            .iter()
            .filter_map(toml::Value::as_str)
            .any(|feat| feat == "fastcdc"),
        "the fastcdc feature must never join the default set: {default_features:?}"
    );
    let fastcdc_features = cargo
        .get("features")
        .and_then(|v| v.get("fastcdc"))
        .and_then(toml::Value::as_array)
        .expect("[features].fastcdc array in Cargo.toml");
    // FL-01: optional `fastcdc = "=5.0.0"` crate, wired only via this feature.
    assert!(
        fastcdc_features
            .iter()
            .filter_map(toml::Value::as_str)
            .any(|feat| feat == "dep:fastcdc"),
        "the fastcdc feature must enable the optional crate via dep:fastcdc: {fastcdc_features:?}"
    );
    for (manifest_name, manifest_raw) in [
        ("Cargo.toml", cargo_raw),
        (
            "crates/libra-core/Cargo.toml",
            fs::read_to_string(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/crates/libra-core/Cargo.toml"
            ))
            .expect("read crates/libra-core/Cargo.toml"),
        ),
    ] {
        let parsed: toml::Value = toml::from_str(&manifest_raw).expect("parse manifest");
        let dep = parsed
            .get("dependencies")
            .and_then(|v| v.get("fastcdc"))
            .and_then(toml::Value::as_table)
            .unwrap_or_else(|| panic!("{manifest_name} must declare [dependencies].fastcdc"));
        assert_eq!(
            dep.get("optional").and_then(toml::Value::as_bool),
            Some(true),
            "{manifest_name} fastcdc dep must stay optional = true: {dep:?}"
        );
        assert_eq!(
            dep.get("version").and_then(toml::Value::as_str),
            Some("=5.0.0"),
            "{manifest_name} fastcdc crate must stay pinned at =5.0.0: {dep:?}"
        );
    }
}

#[test]
fn fastcdc_use_sites_stay_cfg_gated() {
    let utils_mod = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/crates/libra-core/src/utils/mod.rs"
    ))
    .expect("read utils/mod.rs");
    assert!(
        utils_mod.contains("#[cfg(feature = \"fastcdc\")]\npub mod media;"),
        "the utils::media module must stay feature-gated"
    );
    let command_mod =
        fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/command/mod.rs"))
            .expect("read command/mod.rs");
    assert!(
        command_mod.contains("#[cfg(feature = \"fastcdc\")]\npub mod media;"),
        "the command::media module must stay feature-gated"
    );
    // The cli.rs `Media` enum variant and its dispatch arm must be cfg-gated so
    // the default binary has no media command.
    let cli = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/cli.rs"))
        .expect("read cli.rs");
    for site in [
        "Media(command::media::MediaArgs)",
        "Commands::Media(cmd_args)",
    ] {
        for (number, line) in cli.lines().enumerate() {
            if line.contains(site) {
                // Window wide enough to span the multi-line `#[command(…)]`
                // attribute that sits between the `#[cfg]` and the enum variant.
                let window = cli
                    .lines()
                    .skip(number.saturating_sub(7))
                    .take(7)
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    window.contains("#[cfg(feature = \"fastcdc\")]"),
                    "{site} at cli.rs:{} must be cfg-gated:\n{window}",
                    number + 1
                );
            }
        }
    }
}

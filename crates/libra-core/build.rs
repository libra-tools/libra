use std::path::PathBuf;

fn main() {
    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("crates/libra-core must live two levels below workspace root");
    println!(
        "cargo:rustc-env=LIBRA_WORKSPACE_ROOT={}",
        workspace_root.display()
    );
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=LIBRA_OFFICIAL_RELEASE_BUILD");
    println!("cargo:rustc-check-cfg=cfg(libra_official_release)");
    if std::env::var("LIBRA_OFFICIAL_RELEASE_BUILD").as_deref() == Ok("1") {
        println!("cargo:rustc-cfg=libra_official_release");
    }
}

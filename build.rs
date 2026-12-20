//! RC-20: `cargo build` no longer runs the Next.js export. The `web/`
//! directory was deleted after plan-20260920 (RC-20 kept only the version
//! face; the user removed the whole tree — version faces are now three).
//!
//! On Windows MSVC targets this script embeds the PE application manifest that
//! enables long-path support and the UTF-8 active code page.

use std::{env, io, path::PathBuf};

const WINDOWS_MANIFEST: &str = "packaging/windows/libra.exe.manifest";
const WINDOWS_BIN_TARGETS: &[&str] = &["libra", "libra-migrate"];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={WINDOWS_MANIFEST}");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return Ok(());
    }

    // When `gui` is enabled on Windows, `gpui-pre-platform` unconditionally
    // activates `gpui-pre/windows-manifest`, which embeds its own RT_MANIFEST
    // (#1) via `embed-resource` (`gpui.lib`). Passing `/MANIFEST:EMBED`
    // alongside `gpui.lib` causes MSVC `CVTRES` to fail with `CVT1100`.
    // Windows release builds replace `#1` post-link with the unified
    // `packaging/windows/libra.exe.manifest` via Windows SDK `mt.exe`.
    if env::var_os("CARGO_FEATURE_GUI").is_some() {
        return Ok(());
    }

    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "CARGO_MANIFEST_DIR is not set for the build script",
        )
    })?;
    let manifest_path = PathBuf::from(manifest_dir).join(WINDOWS_MANIFEST);
    if !manifest_path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "Windows application manifest is missing at '{}'",
                manifest_path.display()
            ),
        )
        .into());
    }

    let manifest_input = format!("/MANIFESTINPUT:{}", manifest_path.display());
    for &bin in WINDOWS_BIN_TARGETS {
        println!("cargo:rustc-link-arg-bin={bin}=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bin={bin}={manifest_input}");
    }
    Ok(())
}

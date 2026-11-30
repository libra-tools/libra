//! Root test utilities: re-exports all `libra-core` test helpers while keeping
//! `setup_with_new_libra_in` backed by the full CLI `command::init::init`.

use std::path::Path;

pub use libra_core::utils::test::{
    ChangeDirGuard, ConfigDbFixture, ScopedEnvVar, ensure_file, find_cargo_dir, init_debug_logger,
    init_logger, real_libra_helper_binary, reset_working_dir, setup_clean_testing_env_in,
    workspace_root,
};
#[allow(unused_imports)]
pub(crate) use libra_core::utils::test::{CwdLockGuard, cwd_lock_guard, try_cwd_lock_guard};

use crate::{command, internal::config::ConfigKv, utils::util};

/// Switch to test dir and create a new `.libra` using the full CLI `init` path.
pub async fn setup_with_new_libra_in(temp_path: impl AsRef<Path>) {
    command::ensure_lazy_fetch_port_registered();
    setup_clean_testing_env_in(temp_path.as_ref());
    util::reset_objects_storage_cache_for_path(
        &temp_path.as_ref().join(util::ROOT_DIR).join("objects"),
    );
    let _guard = ChangeDirGuard::new(temp_path.as_ref());
    let args = command::init::InitArgs {
        bare: false,
        initial_branch: None,
        repo_directory: temp_path.as_ref().to_str().unwrap().to_string(),
        template: None,
        quiet: false,
        shared: None,
        object_format: None,
        ref_format: None,
        separate_git_dir: None,
        separate_libra_dir: None,
        recurse_submodules: false,
        from_git_repository: None,
        vault: false,
    };
    command::init::init(args).await.unwrap();
    util::reset_objects_storage_cache_for_path(
        &temp_path.as_ref().join(util::ROOT_DIR).join("objects"),
    );

    let _ = ConfigKv::set("user.name", "Libra Test User", false).await;
    let _ = ConfigKv::set("user.email", "libra-test@example.com", false).await;
}

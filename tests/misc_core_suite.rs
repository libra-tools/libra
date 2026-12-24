// Consolidated integration targets from the R6 TBC-01 target mapping.
#![recursion_limit = "256"]

#[path = "change_genealogy_rebase.rs"]
mod change_genealogy_rebase;
#[path = "change_genealogy_squash_split.rs"]
mod change_genealogy_squash_split;
#[path = "change_id_resolution.rs"]
mod change_id_resolution;
#[path = "code_cli_dispatch_test.rs"]
mod code_cli_dispatch_test;
#[path = "code_provider_resolution_test.rs"]
mod code_provider_resolution_test;
#[path = "commit_change_id_header_spike.rs"]
mod commit_change_id_header_spike;
#[path = "commit_fenced_race_test.rs"]
mod commit_fenced_race_test;
#[path = "install_smoke_test.rs"]
mod install_smoke_test;
#[path = "local_client_test.rs"]
mod local_client_test;
#[path = "redaction_contract_test.rs"]
mod redaction_contract_test;
#[path = "verify_pack_multi_test.rs"]
mod verify_pack_multi_test;
#[path = "windows_editors_symlinks_replace_test.rs"]
mod windows_editors_symlinks_replace_test;
#[path = "windows_lfs_test.rs"]
mod windows_lfs_test;
#[path = "windows_net_exit_ux_test.rs"]
mod windows_net_exit_ux_test;
#[path = "windows_p2_polish_test.rs"]
mod windows_p2_polish_test;
#[path = "windows_path_foundation_test.rs"]
mod windows_path_foundation_test;

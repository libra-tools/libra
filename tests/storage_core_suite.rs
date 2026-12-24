// Consolidated integration targets from the R6 TBC-01 target mapping.
#[path = "cloud_live_resources_test.rs"]
mod cloud_live_resources_test;
pub use cloud_live_resources_test::helpers;
#[path = "db_migration_test.rs"]
mod db_migration_test;
#[path = "index_snapshot_roundtrip.rs"]
mod index_snapshot_roundtrip;
#[path = "release_binary_name_test.rs"]
mod release_binary_name_test;
#[path = "sequencer_snapshot_roundtrip.rs"]
mod sequencer_snapshot_roundtrip;
#[path = "storage_r2_test.rs"]
mod storage_r2_test;
#[path = "windows_config_vault_auth_test.rs"]
mod windows_config_vault_auth_test;
#[path = "windows_index_normalization_test.rs"]
mod windows_index_normalization_test;
#[path = "workspace_lease_test.rs"]
mod workspace_lease_test;
#[path = "workspace_snapshot_roundtrip.rs"]
mod workspace_snapshot_roundtrip;

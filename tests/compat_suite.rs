// Compatibility integration tests consolidated from tests/compat/*.rs.
// Keep the original source paths so nested helper modules resolve as before.
// INVARIANT: compat modules intentionally compile their small shared source
// scanner in isolation so each guard remains independently understandable.
#![allow(clippy::duplicate_mod)]

#[path = "compat/agent_architecture_guard.rs"]
mod compat_agent_architecture_guard;
#[path = "compat/agent_bridge_schema_test.rs"]
mod compat_agent_bridge_schema;
#[path = "compat/agent_capability_matrix_pin.rs"]
mod compat_agent_capability_matrix_pin;
#[path = "compat/agent_docs_contract.rs"]
mod compat_agent_docs_contract;
#[path = "compat/agent_run_non_exhaustive_guard.rs"]
mod compat_agent_run_non_exhaustive_guard;
#[path = "compat/all_production_unwrap_guard.rs"]
mod compat_all_production_unwrap_guard;
#[path = "compat/bisect_subcommand_surface.rs"]
mod compat_bisect_subcommand_surface;
#[path = "compat/branch_lossy_wrapper_guard.rs"]
mod compat_branch_lossy_wrapper_guard;
#[path = "compat/broken_pipe_output_test.rs"]
mod compat_broken_pipe_output;
#[path = "compat/checkout_alias_help.rs"]
mod compat_checkout_alias_help;
#[path = "compat/checkout_branch_startpoint_test.rs"]
mod compat_checkout_branch_startpoint;
#[path = "compat/client_storage_production_unwrap_guard.rs"]
mod compat_client_storage_production_unwrap_guard;
#[path = "compat/clone_shallow_integrity_test.rs"]
mod compat_clone_shallow_integrity;
#[path = "compat/command_docs_examples_section.rs"]
mod compat_command_docs_examples_section;
#[path = "compat/commit_amend_no_edit_test.rs"]
mod compat_commit_amend_no_edit;
#[path = "compat/commit_delete_last_tracked_file_test.rs"]
mod compat_commit_delete_last_tracked_file;
#[path = "compat/commit_identity_date_test.rs"]
mod compat_commit_identity_date;
#[path = "compat/config_defaults_edge_cases_test.rs"]
mod compat_config_defaults_edge_cases;
#[path = "compat/config_defaults_semantics_test.rs"]
mod compat_config_defaults_semantics;
#[path = "compat/config_history_defaults_test.rs"]
mod compat_config_history_defaults;
#[path = "compat/config_production_unwrap_guard.rs"]
mod compat_config_production_unwrap_guard;
#[path = "compat/conflict_status_diff_test.rs"]
mod compat_conflict_status_diff;
#[path = "compat/compat_declined_interactive_flags.rs"]
mod compat_declined_interactive_flags;
#[path = "compat/diff_check_safety_test.rs"]
mod compat_diff_check_safety;
#[path = "compat/diff_production_expect_guard.rs"]
mod compat_diff_production_expect_guard;
#[path = "compat/diff_review_options_test.rs"]
mod compat_diff_review_options;
#[path = "compat/error_codes_doc_sync.rs"]
mod compat_error_codes_doc_sync;
#[path = "compat/extra_production_unwrap_guard.rs"]
mod compat_extra_production_unwrap_guard;
#[path = "compat/fastcdc_feature_gate_guard.rs"]
mod compat_fastcdc_feature_gate_guard;
#[path = "compat/fetch_remote_refspec_test.rs"]
mod compat_fetch_remote_refspec;
#[path = "compat/format_patch_flag_surface.rs"]
mod compat_format_patch_flag_surface;
#[path = "compat/format_patch_mail_roundtrip_test.rs"]
mod compat_format_patch_mail_roundtrip;
#[path = "compat/global_config_schema_future_test.rs"]
mod compat_global_config_schema_future;
#[path = "compat/head_production_unwrap_guard.rs"]
mod compat_head_production_unwrap_guard;
#[path = "compat/help_examples_banner.rs"]
mod compat_help_examples_banner;
#[path = "compat/help_flag_descriptions.rs"]
mod compat_help_flag_descriptions;
#[path = "compat/help_no_impl_meta_leak.rs"]
mod compat_help_no_impl_meta_leak;
#[path = "compat/ignore_attributes_sources_test.rs"]
mod compat_ignore_attributes_sources;
#[path = "compat/import_export_roundtrip_test.rs"]
mod compat_import_export_roundtrip;
#[path = "compat/compat_index_flag_preservation.rs"]
mod compat_index_flag_preservation;
#[path = "compat/init_shared_mode_test.rs"]
mod compat_init_shared_mode;
#[path = "compat/install_alias_test.rs"]
mod compat_install_alias;
#[path = "compat/keyring_feature_gate_guard.rs"]
mod compat_keyring_feature_gate_guard;
#[path = "compat/legacy_short_api_pre_r0_equivalence.rs"]
mod compat_legacy_short_api_pre_r0_equivalence;
#[path = "compat/lfs_client_production_unwrap_guard.rs"]
mod compat_lfs_client_production_unwrap_guard;
#[path = "compat/libra_hooks_lifecycle_test.rs"]
mod compat_libra_hooks_lifecycle;
#[path = "compat/compat_local_push_no_cwd_switch.rs"]
mod compat_local_push_no_cwd_switch;
#[path = "compat/machine_porcelain_contract_test.rs"]
mod compat_machine_porcelain_contract;
#[path = "compat/mail_am_basic_test.rs"]
mod compat_mail_am_basic;
#[path = "compat/mailinfo_basic_test.rs"]
mod compat_mailinfo_basic;
#[path = "compat/noninteractive_history_controls_test.rs"]
mod compat_noninteractive_history_controls;
#[path = "compat/compat_object_hash_parsing_guard.rs"]
mod compat_object_hash_parsing_guard;
#[path = "compat/otlp_feature_gate_guard.rs"]
mod compat_otlp_feature_gate_guard;
#[path = "compat/pathspec_magic_test.rs"]
mod compat_pathspec_magic;
#[path = "compat/pretty_format_placeholders_test.rs"]
mod compat_pretty_format_placeholders;
#[path = "compat/preview_no_operation.rs"]
mod compat_preview_no_operation;
#[path = "compat/previous_branch_shortcut_test.rs"]
mod compat_previous_branch_shortcut;
#[path = "compat/pseudo_ref_surface.rs"]
mod compat_pseudo_ref_surface;
#[path = "compat/pull_strategy_flags_surface.rs"]
mod compat_pull_strategy_flags_surface;
#[path = "compat/r0_9_doc_closeout.rs"]
mod compat_r0_9_doc_closeout;
#[path = "compat/release_homebrew_verify.rs"]
mod compat_release_homebrew_verify;
#[path = "compat/release_rclone_env_guard.rs"]
mod compat_release_rclone_env_guard;
#[path = "compat/rev_parse_peel_selectors_test.rs"]
mod compat_rev_parse_peel_selectors;
#[path = "compat/sequencer_message_author_test.rs"]
mod compat_sequencer_message_author;
#[path = "compat/serial_registry.rs"]
mod compat_serial_registry;
#[path = "compat/compat_shallow_walk_helper.rs"]
mod compat_shallow_walk_helper;
#[path = "compat/compat_shared_repo_permissions.rs"]
mod compat_shared_repo_permissions;
#[path = "compat/sqr92_isolation.rs"]
mod compat_sqr92_isolation;
#[path = "compat/stash_subcommand_surface.rs"]
mod compat_stash_subcommand_surface;
#[path = "compat/status_args_parser_compile.rs"]
mod compat_status_args_parser_compile;
#[path = "compat/compat_status_wave0_register.rs"]
mod compat_status_wave0_register;
#[path = "compat/subface_labels.rs"]
mod compat_subface_labels;
#[path = "compat/switch_orphan_root_test.rs"]
mod compat_switch_orphan_root;
#[path = "compat/symlink_basic_test.rs"]
mod compat_symlink_basic;
#[path = "compat/util_production_unwrap_guard.rs"]
mod compat_util_production_unwrap_guard;
#[path = "compat/compat_worktree_blob_writes.rs"]
mod compat_worktree_blob_writes;
#[path = "compat/worktree_delete_dir.rs"]
mod compat_worktree_delete_dir;
#[path = "compat/worktree_docs_v2_layout.rs"]
mod compat_worktree_docs_v2_layout;
#[path = "compat/write_tree_missing_object_test.rs"]
mod compat_write_tree_missing_object;

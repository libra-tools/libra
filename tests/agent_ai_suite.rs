// Consolidated integration targets from the R6 TBC-01 target mapping.
#![recursion_limit = "256"]

#[path = "agent_audit_log_test.rs"]
mod agent_audit_log_test;
#[allow(clippy::module_inception)]
#[path = "agent_bridge_suite_test.rs"]
mod agent_bridge_suite;
#[path = "agent_capture_migration_test.rs"]
mod agent_capture_migration_test;
#[path = "agent_checkpoint_export_test.rs"]
mod agent_checkpoint_export_test;
#[path = "agent_checkpoint_reader_test.rs"]
mod agent_checkpoint_reader_test;
#[path = "agent_checkpoint_redaction_test.rs"]
mod agent_checkpoint_redaction_test;
#[path = "agent_cloud_tombstone_test.rs"]
mod agent_cloud_tombstone_test;
#[path = "agent_coverage_gate_test.rs"]
mod agent_coverage_gate_test;
#[path = "agent_doctor_repair_test.rs"]
mod agent_doctor_repair_test;
#[path = "agent_enable_install_path_test.rs"]
mod agent_enable_install_path_test;
#[path = "agent_graph_test.rs"]
mod agent_graph_test;
#[path = "agent_hook_crash_test.rs"]
mod agent_hook_crash_test;
#[path = "agent_hook_upgrade_isolation_test.rs"]
mod agent_hook_upgrade_isolation_test;
#[path = "agent_import_test.rs"]
mod agent_import_test;
#[path = "agent_investigate_workflow_test.rs"]
mod agent_investigate_workflow_test;
#[path = "agent_lifecycle_event_test.rs"]
mod agent_lifecycle_event_test;
#[path = "agent_local_capture_smoke_test.rs"]
mod agent_local_capture_smoke_test;
#[path = "agent_reasoning_artifact_test.rs"]
mod agent_reasoning_artifact_test;
#[path = "agent_reasoning_contract_test.rs"]
mod agent_reasoning_contract_test;
#[path = "agent_review_workflow_test.rs"]
mod agent_review_workflow_test;
#[path = "agent_rpc_external_test.rs"]
mod agent_rpc_external_test;
#[path = "agent_scope_binding_helper_test.rs"]
mod agent_scope_binding_helper_test;
#[path = "agent_session_promote_redaction_test.rs"]
mod agent_session_promote_redaction_test;
#[path = "agent_shell_operation.rs"]
mod agent_shell_operation;
#[path = "agent_subagent_content_test.rs"]
mod agent_subagent_content_test;
#[path = "agent_transcript_intelligence_test.rs"]
mod agent_transcript_intelligence_test;
#[path = "ai_automation_test.rs"]
mod ai_automation_test;
#[path = "ai_command_safety_test.rs"]
mod ai_command_safety_test;
#[path = "ai_concurrency_lock_test.rs"]
mod ai_concurrency_lock_test;
#[path = "ai_file_undo_test.rs"]
mod ai_file_undo_test;
#[path = "ai_hardening_contract_test.rs"]
mod ai_hardening_contract_test;
#[path = "ai_json_repair_test.rs"]
mod ai_json_repair_test;
#[path = "ai_schema_migration_test.rs"]
mod ai_schema_migration_test;
#[path = "ai_session_jsonl_test.rs"]
mod ai_session_jsonl_test;
#[path = "claude_hook_contract_test.rs"]
mod claude_hook_contract_test;
#[path = "helpers/gc14.rs"]
mod gc14;
#[path = "grok_agent_kind_test.rs"]
mod grok_agent_kind_test;
#[path = "grok_capture_test.rs"]
mod grok_capture_test;
#[cfg(unix)]
#[path = "harness/mod.rs"]
mod harness;
#[path = "memory_agent_run_test.rs"]
mod memory_agent_run_test;
#[path = "memory_agent_session_test.rs"]
mod memory_agent_session_test;
#[path = "memory_projection_test.rs"]
mod memory_projection_test;
#[path = "memory_recall_test.rs"]
mod memory_recall_test;
#[path = "memory_search_test.rs"]
mod memory_search_test;
#[path = "opencode_hook_contract_test.rs"]
mod opencode_hook_contract_test;
#[path = "repo_hook_policy_test.rs"]
mod repo_hook_policy_test;
#[path = "session_capture_docs_contract.rs"]
mod session_capture_docs_contract;
#[path = "windows_hooks_sandbox_test.rs"]
mod windows_hooks_sandbox_test;

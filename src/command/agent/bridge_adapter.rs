//! Root-owned adapter implementing [`libra_ai::agent_bridge::vcs_port::BridgeVcsPort`]
//! against `src/command::{commit,status,log,diff,restore,agent::checkpoint}`.

use std::path::Path;

use git_internal::{
    hash::ObjectHash,
    internal::{
        index::Index,
        object::{commit::Commit, tree::Tree},
    },
};
use libra_ai::{
    agent_bridge::vcs_port::{
        BridgeBoundedDiffSnapshot, BridgeCommitError, BridgeCommitOutcome, BridgeCommitRequest,
        BridgeDiffError, BridgeDiffFile, BridgeDiffOutput, BridgeDiffRequest, BridgeQueryError,
        BridgeRestoreRequest, BridgeRewindPlan, BridgeStatusError, BridgeVcsPort,
        register_bridge_vcs_port,
    },
    checkpoint_input::CheckpointInputSpec,
};
use libra_core::internal::status_types::{Changes, HeadTreeSnapshot, WorktreeStamps};

use crate::{
    command::{
        agent::{
            checkpoint::{
                build_rewind_plan, query_checkpoint_list_page, query_checkpoint_show_data,
                resolve_checkpoint_input_spec,
            },
            session::{query_session_list_page, query_session_show_data},
            workspace::{query_workspace_list_json, query_workspace_show_json},
        },
        commit::{
            CommitArgs, CommitError, ensure_bridge_prepared_recovery_has_no_sequences,
            resume_prepared_bridge_commit, run_commit,
        },
        diff::{
            BoundedDiffSnapshot, DiffArgs, DiffError, DiffOutput, DiffSnapshot,
            diff_index_snapshot, run_diff_for_service, run_diff_for_service_bounded,
        },
        log::get_reachable_commits,
        restore::{RestoreArgs, execute_checked_typed},
        status,
    },
    utils::{
        error::{CliError, StableErrorCode},
        output::OutputConfig,
    },
};

struct RootBridgeVcsAdapter;

static ROOT_BRIDGE_VCS_ADAPTER: RootBridgeVcsAdapter = RootBridgeVcsAdapter;

/// Register [`RootBridgeVcsAdapter`] with `libra-ai` (idempotent).
pub(crate) fn ensure_bridge_vcs_port_registered() {
    register_bridge_vcs_port(&ROOT_BRIDGE_VCS_ADAPTER);
}

fn service_output() -> OutputConfig {
    use crate::utils::output::{ColorChoice, JsonFormat, ProgressMode, ProgressPreference};
    OutputConfig {
        json_format: Some(JsonFormat::Compact),
        color: ColorChoice::Never,
        pager: false,
        quiet: true,
        exit_code_on_warning: false,
        progress: ProgressMode::None,
        progress_preference: ProgressPreference::None,
    }
}

fn map_commit_error(error: CommitError) -> BridgeCommitError {
    match error {
        CommitError::BridgeFenceChanged => BridgeCommitError::BridgeFenceChanged,
        CommitError::HookRefusedByPolicy { hook } => {
            BridgeCommitError::HookRefused(hook.to_string())
        }
        other => BridgeCommitError::Other(other.to_string()),
    }
}

fn map_query_error(error: CliError) -> BridgeQueryError {
    let stable = error.stable_code();
    BridgeQueryError {
        stable_code: stable.as_str(),
        message: error.message().to_string(),
        is_usage: stable == StableErrorCode::CliInvalidArguments,
    }
}

fn map_diff_error(error: DiffError) -> BridgeDiffError {
    match error {
        DiffError::NotInRepo => BridgeDiffError::NotInRepo,
        other => BridgeDiffError::Other(other.to_string()),
    }
}

fn map_diff_output(output: DiffOutput) -> BridgeDiffOutput {
    BridgeDiffOutput {
        old_ref: output.old_ref,
        new_ref: output.new_ref,
        files_changed: output.files_changed,
        total_insertions: output.total_insertions,
        total_deletions: output.total_deletions,
        files: output
            .files
            .into_iter()
            .map(|file| {
                let raw_patch = file.raw_patch().to_string();
                BridgeDiffFile {
                    path: file.path,
                    status: file.status,
                    insertions: file.insertions,
                    deletions: file.deletions,
                    rename_from: file.rename_from,
                    binary: file.binary.is_some(),
                    raw_patch,
                    patch_omitted: file.patch_omitted,
                    omitted_reason: file.omitted_reason,
                }
            })
            .collect(),
        files_omitted: output.files_omitted,
    }
}

#[async_trait::async_trait(?Send)]
impl BridgeVcsPort for RootBridgeVcsAdapter {
    async fn run_commit(
        &self,
        req: BridgeCommitRequest,
    ) -> Result<BridgeCommitOutcome, BridgeCommitError> {
        let refuse_hooks = req.refuse_hooks;
        let is_fenced = req.expected_parent.is_some();
        let args = CommitArgs {
            message: Some(req.message),
            signoff: req.signoff,
            allow_empty: req.allow_empty,
            expected_parent: req.expected_parent,
            expected_head_ref: req.expected_head_ref,
            expected_tree: req.expected_tree,
            ..CommitArgs::default()
        };
        let run_inner = |args: CommitArgs| async move {
            if refuse_hooks {
                crate::internal::repo_hooks::with_hook_policy(
                    crate::internal::repo_hooks::HookPolicy::Refuse,
                    Box::pin(run_commit(args, &service_output())),
                )
                .await
            } else {
                Box::pin(run_commit(args, &service_output())).await
            }
        };
        // Fenced MCP commits (MC-18/MC-08) rely on `commit`'s atomic ref/reflog
        // CAS and MCP's private write lock rather than wrapping the whole commit
        // in `run_with_operation`'s worktree lease, so concurrent CLI commits can
        // advance HEAD without deadlocking and are rejected atomically with
        // `LBR-AGENT-038`. Unguarded Harness commits keep `run_with_operation`.
        let outcome = if !is_fenced
            && crate::internal::operation::current_operation_id().is_none()
            && let Some(scope) = crate::internal::worktree_scope::WorktreeScope::request_scope()
        {
            let meta = crate::internal::operation::OperationMetaV2 {
                command_name: Some("commit".to_string()),
                description: Some("agent commit".to_string()),
                ..crate::internal::operation::OperationMetaV2::default()
            };
            let captured_err = std::cell::RefCell::new(None);
            let op_outcome = Box::pin(crate::internal::operation::run_with_operation(
                &scope,
                meta,
                crate::internal::operation::MutationClass::RepoMutation,
                |_txn| {
                    let captured_err = &captured_err;
                    Box::pin(async move {
                        match run_inner(args).await {
                            Ok(out) => Ok(out),
                            Err(err) => {
                                let msg = err.to_string();
                                *captured_err.borrow_mut() = Some(err);
                                Err(crate::internal::operation::OperationError::Cli(
                                    crate::utils::error::CliError::failure(msg),
                                ))
                            }
                        }
                    })
                },
            ))
            .await;
            match op_outcome {
                Ok(res) => res.value,
                Err(op_err) => {
                    if let Some(err) = captured_err.into_inner() {
                        return Err(map_commit_error(err));
                    }
                    return Err(BridgeCommitError::Other(op_err.to_string()));
                }
            }
        } else if is_fenced {
            // Execute without an outer pinned request scope so change-revision
            // persistence records a standalone revision without requiring an
            // outer `run_with_operation` worktree lease that would serialize
            // competing CLI commits before `update_head_and_reflog`'s CAS.
            crate::internal::worktree_scope::with_request_scope(None, run_inner(args))
                .await
                .map_err(map_commit_error)?
        } else {
            run_inner(args).await.map_err(map_commit_error)?
        };
        let post_commit_skipped =
            outcome.post_commit == crate::internal::repo_hooks::AdvisoryOutcome::RefusedByPolicy;
        let output = outcome.output;
        Ok(BridgeCommitOutcome {
            commit: output.commit,
            short_id: output.short_id,
            subject: output.subject,
            branch: output.branch,
            head: output.head,
            root_commit: output.root_commit,
            signoff: output.signoff,
            signed: output.signed,
            post_commit_skipped,
        })
    }

    fn runnable_commit_hooks(&self) -> Result<Vec<String>, String> {
        crate::internal::repo_hooks::runnable_commit_hooks()
            .map(|hooks| {
                hooks
                    .into_iter()
                    .map(|hook| hook.as_str().to_string())
                    .collect()
            })
            .map_err(|error| error.to_string())
    }

    async fn ensure_prepared_recovery_has_no_sequences(&self) -> Result<(), String> {
        ensure_bridge_prepared_recovery_has_no_sequences().await
    }

    async fn resume_prepared_bridge_commit(
        &self,
        commit_id: &str,
        commit_message: &str,
    ) -> Result<(), BridgeCommitError> {
        resume_prepared_bridge_commit(commit_id, commit_message)
            .await
            .map_err(map_commit_error)
    }

    fn load_head_tree_snapshot(
        &self,
        head_oid: &ObjectHash,
    ) -> Result<HeadTreeSnapshot, BridgeStatusError> {
        status::load_head_tree_snapshot(head_oid)
            .map_err(|error| BridgeStatusError::new(error.to_string()))
    }

    fn changes_to_be_committed_with_head(
        &self,
        index: &Index,
        head_tree: Option<&HeadTreeSnapshot>,
    ) -> Changes {
        status::changes_to_be_committed_with_head(index, head_tree)
    }

    async fn changes_to_be_committed_safe(&self) -> Result<Changes, BridgeStatusError> {
        status::changes_to_be_committed_safe()
            .await
            .map_err(|error| BridgeStatusError::new(error.to_string()))
    }

    fn changes_to_be_staged(&self) -> Result<Changes, BridgeStatusError> {
        status::changes_to_be_staged().map_err(|error| BridgeStatusError::new(error.to_string()))
    }

    fn changes_to_be_staged_split_with_index_observation(
        &self,
        workdir: &Path,
        index: &Index,
        ignore_case: bool,
        file_mode: bool,
        staged: &Changes,
    ) -> Result<(Changes, Changes, Option<WorktreeStamps>), BridgeStatusError> {
        let workdir_buf = workdir.to_path_buf();
        status::changes_to_be_staged_split_with_index_observation(
            &workdir_buf,
            index,
            ignore_case,
            file_mode,
            staged,
        )
        .map_err(|error| BridgeStatusError::new(error.to_string()))
    }

    fn effective_ignore_case_for_workdir(&self, workdir: &Path) -> Result<bool, BridgeStatusError> {
        status::effective_ignore_case_for_workdir(workdir)
            .map_err(|error| BridgeStatusError::new(error.to_string()))
    }

    fn default_core_file_mode(&self) -> bool {
        status::default_core_file_mode()
    }

    async fn collect_status_json_envelope_bounded(
        &self,
        working_dir: &Path,
        max_entries: usize,
    ) -> Result<serde_json::Value, BridgeStatusError> {
        let budget = status::StatusCollectionBudget {
            max_entries,
            ..status::StatusCollectionBudget::default()
        };
        status::collect_status_json_envelope_bounded(working_dir, budget)
            .await
            .map_err(|error| BridgeStatusError::new(error.to_string()))
    }

    async fn get_reachable_commits(
        &self,
        head_oid: String,
        max_depth: Option<usize>,
    ) -> anyhow::Result<Vec<Commit>> {
        get_reachable_commits(head_oid, max_depth)
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))
    }

    async fn run_diff_for_service(
        &self,
        req: BridgeDiffRequest,
    ) -> Result<BridgeDiffOutput, BridgeDiffError> {
        let mut args = DiffArgs::for_service(req.staged, req.old, req.paths);
        args.new = req.new;
        run_diff_for_service(args)
            .await
            .map(map_diff_output)
            .map_err(map_diff_error)
    }

    async fn run_diff_for_service_bounded(
        &self,
        req: BridgeDiffRequest,
        snapshot: Option<BridgeBoundedDiffSnapshot>,
    ) -> Result<BridgeDiffOutput, BridgeDiffError> {
        let mut args = DiffArgs::for_service(req.staged, req.old, req.paths);
        args.new = req.new;
        let snapshot = snapshot.map(|s| BoundedDiffSnapshot {
            old_label: s.old_label,
            old_blobs: s.old_blobs,
            old_modes: s.old_modes,
            new_label: s.new_label,
            new_blobs: s.new_blobs,
            new_modes: s.new_modes,
        });
        run_diff_for_service_bounded(args, snapshot)
            .await
            .map(map_diff_output)
            .map_err(map_diff_error)
    }

    async fn run_diff_index_snapshot(
        &self,
        head: Option<(ObjectHash, Tree)>,
        index: Index,
        paths: Vec<String>,
    ) -> Result<BridgeDiffOutput, BridgeDiffError> {
        diff_index_snapshot(DiffSnapshot { head, index }, paths)
            .await
            .map(map_diff_output)
            .map_err(map_diff_error)
    }

    async fn run_restore_checked(&self, req: BridgeRestoreRequest) -> anyhow::Result<()> {
        let args = RestoreArgs {
            pathspec: req.pathspec,
            source: req.source,
            worktree: req.worktree,
            ..RestoreArgs::default()
        };
        execute_checked_typed(args)
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))
    }

    fn build_rewind_plan(&self, target: &ObjectHash) -> anyhow::Result<BridgeRewindPlan> {
        let plan = build_rewind_plan(target)?;
        Ok(BridgeRewindPlan {
            restored_paths: plan.restore.len(),
            deleted_paths: plan.delete.len(),
        })
    }

    async fn resolve_checkpoint_input_spec(
        &self,
        spec: &str,
    ) -> Result<CheckpointInputSpec, String> {
        resolve_checkpoint_input_spec(spec)
            .await
            .map_err(|error| error.to_string())
    }

    async fn query_workspace_list(
        &self,
        states: Vec<String>,
        limit: Option<u64>,
        cursor: Option<String>,
    ) -> Result<serde_json::Value, BridgeQueryError> {
        let states = if states.is_empty() {
            None
        } else {
            Some(states)
        };
        query_workspace_list_json(states, limit, cursor)
            .await
            .map_err(map_query_error)
    }

    async fn query_workspace_show(
        &self,
        workspace_id: &str,
    ) -> Result<serde_json::Value, BridgeQueryError> {
        query_workspace_show_json(workspace_id)
            .await
            .map_err(map_query_error)
    }

    async fn query_trace_session_list(
        &self,
        agent: Option<String>,
        state: Option<String>,
        limit: Option<u64>,
        cursor: Option<String>,
    ) -> Result<serde_json::Value, BridgeQueryError> {
        let (page, _clamp_note) = query_session_list_page(
            agent.as_deref(),
            state.as_deref(),
            limit,
            cursor.as_deref(),
            true,
        )
        .await
        .map_err(map_query_error)?;
        serde_json::to_value(page).map_err(|err| BridgeQueryError {
            stable_code: StableErrorCode::InternalInvariant.as_str(),
            message: format!("failed to serialize session list page: {err}"),
            is_usage: false,
        })
    }

    async fn query_trace_session_show(
        &self,
        session_id: &str,
    ) -> Result<serde_json::Value, BridgeQueryError> {
        let data = query_session_show_data(session_id, 1, true)
            .await
            .map_err(map_query_error)?;
        data.to_json_value().map_err(map_query_error)
    }

    async fn query_trace_checkpoint_list(
        &self,
        session: Option<String>,
        limit: Option<u64>,
        cursor: Option<String>,
    ) -> Result<serde_json::Value, BridgeQueryError> {
        let (page, _clamp_note) =
            query_checkpoint_list_page(session.as_deref(), limit, cursor.as_deref(), true)
                .await
                .map_err(map_query_error)?;
        serde_json::to_value(page).map_err(|err| BridgeQueryError {
            stable_code: StableErrorCode::InternalInvariant.as_str(),
            message: format!("failed to serialize checkpoint list page: {err}"),
            is_usage: false,
        })
    }

    async fn query_trace_checkpoint_show(
        &self,
        checkpoint_id: &str,
    ) -> Result<serde_json::Value, BridgeQueryError> {
        let data = query_checkpoint_show_data(checkpoint_id, false, true)
            .await
            .map_err(map_query_error)?;
        Ok(data.to_json_value())
    }
}

//! CS-12d: Owner explicit deletion of a managed repository.
//!
//! Runs completely outside any existing `.libra` repository and NEVER touches
//! self-managed D1/R2 destinations. Consumes CS-08d owner deletable discovery
//! (`GET /api/repository-storage/repositories?subject_id=S&view=deletable`) and
//! CS-09d fenced conditional deletion (`POST /api/repository-storage/delete`).

use std::collections::HashSet;

use clap::Parser;
use libra_core::utils::{
    error::CliResult,
    output::{OutputConfig, emit_json_data},
};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

use super::{
    managed_snapshot::{ManagedCloudError, ManagedResult},
    managed_sync::{
        DEFAULT_MANAGED_HOST, DiscoveredDeletableRepository, DiscoveredSubject,
        MAX_DISCOVERY_PAGES, ManagedStorageClient, validate_next_discovery_cursor,
    },
};

/// Arguments for `libra cloud delete`.
#[derive(Parser, Debug, Clone)]
#[command(about = "Explicitly delete a managed storage repository (owner role required)")]
pub struct ManagedDeleteArgs {
    /// Managed storage service origin (https://, or loopback http:// for local testing)
    #[arg(long, value_name = "ORIGIN", default_value = DEFAULT_MANAGED_HOST)]
    pub host: String,

    /// Paginate and list authorized subjects and roles for the logged-in account
    #[arg(long)]
    pub list_subjects: bool,

    /// Paginate and list deletable active repositories (including unpublished ones) in --subject
    #[arg(long)]
    pub list_deletable: bool,

    /// Authorized subject ID (owner role required for deletion)
    #[arg(long, value_name = "SUBJECT_ID")]
    pub subject: Option<String>,

    /// Managed repository ID to delete
    #[arg(long, value_name = "REPO_ID")]
    pub repo_id: Option<String>,

    /// Expected repository incarnation from --list-deletable
    #[arg(long, value_name = "N")]
    pub incarnation: Option<u64>,

    /// Expected fencing epoch from --list-deletable
    #[arg(long, value_name = "EPOCH")]
    pub expected_fencing_epoch: Option<u64>,

    /// Expected current published generation (omit for an unpublished active repository)
    #[arg(long, value_name = "GEN")]
    pub expected_generation: Option<u64>,

    /// Explicitly confirm permanent deletion of the repository and its published snapshots
    #[arg(long)]
    pub confirm_delete: bool,

    /// Explicit idempotency key for safe retry on lost 202 acceptance responses
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedDeleteSubjectsOutput {
    pub host: String,
    pub items: Vec<DiscoveredSubject>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedDeletableListOutput {
    pub host: String,
    pub subject_id: String,
    pub items: Vec<DiscoveredDeletableRepository>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedDeleteAcceptedOutput {
    pub host: String,
    pub subject_id: String,
    pub repository_id: String,
    pub incarnation: String,
    pub fencing_epoch: String,
    pub state: String,
    pub deleted_generation: Option<String>,
    pub accepted_at: String,
    pub readback_until: String,
    pub idempotency_key: String,
    pub reclamation_note: String,
}

#[derive(Debug, Deserialize)]
struct DeleteReceiptWire {
    subject_id: String,
    repository_id: String,
    incarnation: String,
    fencing_epoch: String,
    state: String,
    deleted_generation: Option<String>,
    accepted_at: String,
    readback_until: String,
}

/// Core CS-12d owner explicit delete execution.
pub async fn run_managed_delete(
    args: &ManagedDeleteArgs,
) -> ManagedResult<ManagedDeleteAcceptedOutput> {
    let subject_id = args.subject.as_deref().ok_or_else(|| {
        ManagedCloudError::InvalidArguments(
            "--subject <SUBJECT_ID> is required for `libra cloud delete`".to_string(),
        )
    })?;
    let repo_id = args.repo_id.as_deref().ok_or_else(|| {
        ManagedCloudError::InvalidArguments(
            "--repo-id <REPO_ID> is required for `libra cloud delete`".to_string(),
        )
    })?;
    let incarnation = args.incarnation.ok_or_else(|| {
        ManagedCloudError::InvalidArguments(
            "--incarnation <N> is required for `libra cloud delete` (from --list-deletable)"
                .to_string(),
        )
    })?;
    let fencing_epoch = args.expected_fencing_epoch.ok_or_else(|| {
        ManagedCloudError::InvalidArguments(
            "--expected-fencing-epoch <EPOCH> is required for `libra cloud delete` (from --list-deletable)"
                .to_string(),
        )
    })?;

    if !args.confirm_delete {
        let gen_label = args
            .expected_generation
            .map(|g| g.to_string())
            .unwrap_or_else(|| "none (unpublished)".to_string());
        return Err(ManagedCloudError::OperationBlocked {
            code: "CONFIRM_DELETE_REQUIRED".to_string(),
            detail: format!(
                "permanent deletion of managed repository '{repo_id}' (subject='{subject_id}', incarnation={incarnation}, fencing_epoch={fencing_epoch}, generation={gen_label}) removes the published pointer permanently; active reads will still drain before background reclamation completes. Re-run with --confirm-delete to proceed"
            ),
        });
    }

    let client = ManagedStorageClient::connect(&args.host).await?;
    let idempotency_key = args
        .idempotency_key
        .clone()
        .unwrap_or_else(|| format!("del-{}", uuid::Uuid::now_v7().hyphenated()));

    let body = serde_json::json!({
        "subject_id": subject_id,
        "repository_id": repo_id,
        "incarnation": incarnation.to_string(),
        "expected_fencing_epoch": fencing_epoch.to_string(),
        "expected_generation": args.expected_generation.map(|g| g.to_string()),
        "idempotency_key": idempotency_key,
    });

    // POST /api/repository-storage/delete with bounded identical-key retries on lost 202 / 503 responses.
    let (status, val) = client
        .post_json_idempotent(
            "delete",
            &body,
            &format!("idempotency_key={idempotency_key}"),
        )
        .await?;

    if status != StatusCode::ACCEPTED && status != StatusCode::OK {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "unexpected HTTP status {} from managed delete",
            status.as_u16()
        )));
    }

    let receipt: DeleteReceiptWire = serde_json::from_value(val).map_err(|e| {
        ManagedCloudError::ProtocolUnsupported(format!("invalid delete receipt JSON: {e}"))
    })?;

    Ok(ManagedDeleteAcceptedOutput {
        host: client.origin().to_string(),
        subject_id: receipt.subject_id,
        repository_id: receipt.repository_id,
        incarnation: receipt.incarnation,
        fencing_epoch: receipt.fencing_epoch,
        state: receipt.state,
        deleted_generation: receipt.deleted_generation,
        accepted_at: receipt.accepted_at,
        readback_until: receipt.readback_until,
        idempotency_key,
        reclamation_note: "Deletion accepted. Active restore reads must drain before scheduled background reclamation frees stored objects and releases the repository place."
            .to_string(),
    })
}

/// Paginate deletable active repositories for `subject_id` while tracking seen non-empty cursors
/// (`HashSet<String>`) and enforcing the hard [`MAX_DISCOVERY_PAGES`] (1,024) page cap.
pub async fn discover_deletable_repositories(
    client: &ManagedStorageClient,
    subject_id: &str,
) -> ManagedResult<Vec<DiscoveredDeletableRepository>> {
    let mut all_items = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors: HashSet<String> = HashSet::new();

    for page_num in 1..=MAX_DISCOVERY_PAGES {
        let (items, next_cursor) = client
            .fetch_deletable_repositories_page(subject_id, cursor.as_deref())
            .await?;
        all_items.extend(items);
        match validate_next_discovery_cursor(
            next_cursor.as_ref(),
            &mut seen_cursors,
            page_num,
            "deletable repository discovery",
        )? {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    Ok(all_items)
}

/// CLI entrypoint for `libra cloud delete`.
pub async fn execute_managed_delete(
    args: ManagedDeleteArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    if args.list_subjects {
        let client = ManagedStorageClient::connect(&args.host)
            .await
            .map_err(|e| e.into_cli_error("delete"))?;
        let (items, _) = client
            .list_subjects()
            .await
            .map_err(|e| e.into_cli_error("delete"))?;
        let out = ManagedDeleteSubjectsOutput {
            host: client.origin().to_string(),
            items,
        };
        if output.is_json() {
            emit_json_data("cloud.delete.subjects", &out, output)?;
        } else if !output.quiet {
            println!(
                "Authorized subjects on {} (owner role required to delete):",
                out.host
            );
            for item in &out.items {
                println!(
                    "  {}  ({})  role={}",
                    item.subject_id, item.display_name, item.role
                );
            }
        }
        return Ok(());
    }

    if args.list_deletable {
        let subject = args.subject.as_deref().ok_or_else(|| {
            ManagedCloudError::InvalidArguments(
                "--subject <SUBJECT_ID> is required with --list-deletable".to_string(),
            )
            .into_cli_error("delete")
        })?;
        let client = ManagedStorageClient::connect(&args.host)
            .await
            .map_err(|e| e.into_cli_error("delete"))?;
        let items = discover_deletable_repositories(&client, subject)
            .await
            .map_err(|e| e.into_cli_error("delete"))?;
        let out = ManagedDeletableListOutput {
            host: client.origin().to_string(),
            subject_id: subject.to_string(),
            items,
        };
        if output.is_json() {
            emit_json_data("cloud.delete.repositories", &out, output)?;
        } else if !output.quiet {
            println!(
                "Deletable active repositories in subject {}:",
                out.subject_id
            );
            for item in &out.items {
                let gen_display = item.current_generation.as_deref().unwrap_or("none");
                println!(
                    "  {}  incarnation={}  fencing_epoch={}  generation={}  ({})",
                    item.repository_id,
                    item.incarnation,
                    item.fencing_epoch,
                    gen_display,
                    item.display_name
                );
            }
        }
        return Ok(());
    }

    let accepted = run_managed_delete(&args)
        .await
        .map_err(|e| e.into_cli_error("delete"))?;

    if output.is_json() {
        emit_json_data("cloud.delete", &accepted, output)?;
    } else if !output.quiet {
        println!(
            "Deletion accepted (202): repository={} incarnation={} fencing_epoch={} state={}",
            accepted.repository_id, accepted.incarnation, accepted.fencing_epoch, accepted.state
        );
        println!(
            "  Deleted generation: {}",
            accepted.deleted_generation.as_deref().unwrap_or("none")
        );
        println!("  Accepted at:        {}", accepted.accepted_at);
        println!("  Readback until:     {}", accepted.readback_until);
        println!("  Idempotency key:    {}", accepted.idempotency_key);
        println!("  Note:               {}", accepted.reclamation_note);
    }
    Ok(())
}

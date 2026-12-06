use std::collections::HashMap;

use crate::{
    command::{
        show_ref::{
            ShowRefArgs, ShowRefEntry, collect_raw_show_ref_entries,
            list_symbolic_refs_for_show_ref, resolve_symref_target_hash,
        },
        show_ref_render::{ShowRefRenderOptions, render_show_ref_entries},
    },
    internal::pseudo_ref::{PseudoRef, WorktreePseudoRefs},
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
    },
};

async fn resolve_exact_non_refs_entry(
    refname: &str,
    entries: &[ShowRefEntry],
) -> CliResult<Option<ShowRefEntry>> {
    if let Some(pseudo) = PseudoRef::parse(refname) {
        let resolved = WorktreePseudoRefs::for_request()
            .resolve(pseudo)
            .await
            .map_err(|err| {
                CliError::fatal(format!("failed to resolve pseudo-ref '{refname}': {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
        if let Some(res) = resolved {
            return Ok(Some(ShowRefEntry {
                hash: res.oid.to_string(),
                refname: refname.to_string(),
            }));
        }
    }
    if !refname.starts_with("refs/") && refname != "HEAD" {
        let sym_rows = list_symbolic_refs_for_show_ref().await?;
        if !sym_rows.is_empty() {
            let sym_map: HashMap<String, String> = sym_rows.into_iter().collect();
            if sym_map.contains_key(refname) {
                let direct_map: HashMap<String, String> = entries
                    .iter()
                    .filter(|e| !e.refname.ends_with("^{}"))
                    .map(|e| (e.refname.clone(), e.hash.clone()))
                    .collect();
                if let Some(hash) = resolve_symref_target_hash(refname, &sym_map, &direct_map) {
                    return Ok(Some(ShowRefEntry {
                        hash,
                        refname: refname.to_string(),
                    }));
                }
            }
        }
    }
    Ok(None)
}

pub(crate) async fn execute_verify(args: &ShowRefArgs, output: &OutputConfig) -> CliResult<()> {
    if args.pattern.is_empty() {
        return Err(CliError::command_usage("--verify requires a reference").with_exit_code(128));
    }

    let entries = collect_raw_show_ref_entries(true, true, true, args.dereference).await?;
    let mut verified = Vec::new();
    for refname in &args.pattern {
        if let Some(index) = entries.iter().position(|entry| entry.refname == *refname) {
            verified.push(entries[index].clone());
            if args.dereference
                && let Some(next) = entries.get(index + 1)
                && next.refname == format!("{refname}^{{}}")
            {
                verified.push(next.clone());
            }
            continue;
        }
        if let Some(extra) = resolve_exact_non_refs_entry(refname, &entries).await? {
            verified.push(extra);
            continue;
        }
        let exit_code = if output.quiet { 1 } else { 128 };
        return Err(CliError::failure(format!("'{refname}' - not a valid ref"))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_exit_code(exit_code));
    }

    render_show_ref_entries(
        &verified,
        ShowRefRenderOptions::from_args(args.hash, args.abbrev),
        output,
    )
}

pub(crate) async fn execute_exists(args: &ShowRefArgs, output: &OutputConfig) -> CliResult<()> {
    if args.pattern.len() != 1 {
        let message = if args.pattern.is_empty() {
            "--exists requires a reference"
        } else {
            "--exists requires exactly one reference"
        };
        return Err(CliError::command_usage(message).with_exit_code(128));
    }

    let refname = &args.pattern[0];
    let entries = collect_raw_show_ref_entries(true, true, true, false).await?;
    let exists = entries.iter().any(|entry| entry.refname == *refname)
        || resolve_exact_non_refs_entry(refname, &entries)
            .await?
            .is_some();
    if !exists {
        return Err(
            CliError::failure(format!("reference does not exist: {refname}"))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_exit_code(2),
        );
    }

    if !output.is_json() {
        return Ok(());
    }
    emit_json_data(
        "show-ref",
        &serde_json::json!({ "exists": true, "refname": refname }),
        output,
    )
}

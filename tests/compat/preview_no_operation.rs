//! compat guard: every clap `dry_run` field under `src/command/**` must be
//! registered by concrete clap parameter struct or subcommand enum variant
//! (`<rel_file>::<Struct>` or `<rel_file>::<Enum>::<Variant>`) as either an
//! explicit preview (classified `ReadOnly` by `operation_class_for_command` and
//! verified by `cli::tests::preview_invocations_are_read_only`) or an accepted
//! exception.
//!
//! Issue #483 / ADR-CO-05 / CO-04: keying by concrete struct / enum variant
//! (parsed via `syn`, ignoring non-clap output structs such as `AddOutput` and
//! `CleanOutput`) guarantees that even adding a second independent `dry_run`
//! subcommand inside an already-registered command file fails here with an
//! actionable hint.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use syn::visit::Visit;

/// Preview clap fields classified `MutationClass::ReadOnly` in `src/cli.rs`.
/// Tuple: `(concrete_key, cli.rs classification marker, preview_invocations_are_read_only marker)`.
const CLASSIFIED: &[(&str, &str, &str)] = &[
    (
        "add.rs::AddArgs",
        "command::add::AddArgs { dry_run: true",
        "\"add\", \"-n\"",
    ),
    (
        "remove.rs::RemoveArgs",
        "command::remove::RemoveArgs { dry_run: true",
        "\"rm\", \"--dry-run\"",
    ),
    (
        "clean.rs::CleanArgs",
        "command::clean::CleanArgs { dry_run: true",
        "\"clean\", \"-n\"",
    ),
    (
        "mv.rs::MvArgs",
        "command::mv::MvArgs { dry_run: true",
        "\"mv\", \"-n\"",
    ),
    (
        "read_tree.rs::ReadTreeArgs",
        "command::read_tree::ReadTreeArgs { dry_run: true",
        "\"read-tree\", \"-n\"",
    ),
    (
        "prune.rs::PruneArgs",
        "command::prune::PruneArgs { dry_run: true",
        "\"prune\", \"--dry-run\"",
    ),
    (
        "reflog.rs::Subcommands::Expire",
        "command::reflog::reflog_is_read_only_query",
        "\"reflog\", \"expire\", \"--dry-run\"",
    ),
    (
        "alternates.rs::AlternatesCommand::Prune",
        "command::alternates::AlternatesCommand::Prune { dry_run: true",
        "\"alternates\", \"prune\", \"--dry-run\"",
    ),
    (
        "cache.rs::CacheCommand::Evict",
        "command::cache::CacheCommand::Evict { dry_run: true",
        "\"cache\", \"evict\", \"--dry-run\"",
    ),
    // Pre-existing precedents (own preview classification, not part of #483).
    (
        "commit.rs::CommitArgs",
        "args.dry_run || args.porcelain",
        "\"commit\", \"--dry-run\"",
    ),
    (
        "branch.rs::BranchArgs",
        "command::branch::branch_is_read_only_query",
        "\"branch\", \"--delete-merged\", \"main\", \"--dry-run\"",
    ),
    (
        "merge.rs::MergeArgs",
        "Commands::Merge(args) if args.dry_run",
        "\"merge\", \"--dry-run\"",
    ),
    (
        "notes.rs::NotesSubcommand::Prune",
        "command::notes::notes_is_read_only_query",
        "\"notes\", \"prune\", \"--dry-run\"",
    ),
    (
        "remote.rs::RemoteCmds::Prune",
        "command::remote::remote_is_read_only_query",
        "\"remote\", \"prune\", \"--dry-run\"",
    ),
];

/// Concrete clap `dry_run` fields with accepted disposition: either the
/// command owns its own operation boundary (`command_has_existing_operation_boundary`),
/// or it is a network/stream/worktree-layout preview explicitly cataloged outside
/// CO-04's three repository previews.
const ACCEPTED: &[(&str, &str)] = &[
    (
        "agent/mod.rs::CleanArgs",
        "Commands::Agent(_) owns its own operation boundary",
    ),
    (
        "agent/mod.rs::CheckpointRewindArgs",
        "Commands::Agent(_) owns its own operation boundary",
    ),
    (
        "file.rs::FileCommand::Obliterate",
        "Commands::File(_) owns its own operation boundary",
    ),
    (
        "maintenance.rs::MaintenanceSubcommand::Run",
        "Commands::Maintenance(_) owns its own operation boundary",
    ),
    (
        "op.rs::OpCommand::Restore",
        "Commands::Op(_) owns its own operation boundary",
    ),
    (
        "op.rs::OpCommand::Undo",
        "Commands::Op(_) owns its own operation boundary",
    ),
    (
        "op.rs::OpCommand::Redo",
        "Commands::Op(_) owns its own operation boundary",
    ),
    (
        "op.rs::OpCommand::Revert",
        "Commands::Op(_) owns its own operation boundary",
    ),
    (
        "op.rs::OpCommand::Reconcile",
        "Commands::Op(_) owns its own operation boundary",
    ),
    (
        "op.rs::OpCommand::Doctor",
        "Commands::Op(_) owns its own operation boundary",
    ),
    (
        "fast_import.rs::FastImportArgs",
        "stream-import preview outside CO-04 scope (cataloged in #483 census)",
    ),
    (
        "fetch.rs::FetchArgs",
        "network preview explicitly out-of-scope of #483 CO-04",
    ),
    (
        "push.rs::PushArgs",
        "network preview explicitly out-of-scope of #483 CO-04",
    ),
    (
        "hydrate.rs::HydrateArgs",
        "tiered-storage network hydration preview outside CO-04 scope",
    ),
    (
        "worktree.rs::WorktreeSubcommand::Repair",
        "worktree --migrate-layout --dry-run (LibraStateMutation) outside CO-04 scope",
    ),
    (
        "worktree-fuse.rs::WorktreeSubcommand::Repair",
        "FUSE-gated worktree module mirror of worktree.rs::WorktreeSubcommand::Repair",
    ),
];

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read src/command") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            walk(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn has_clap_derive(attrs: &[syn::Attribute], targets: &[&str]) -> bool {
    for attr in attrs {
        if !attr.path().is_ident("derive") {
            continue;
        }
        let mut matched = false;
        let _ = attr.parse_nested_meta(|meta| {
            if let Some(ident) = meta.path.get_ident() {
                let name = ident.to_string();
                if targets.contains(&name.as_str()) {
                    matched = true;
                }
            } else if let Some(seg) = meta.path.segments.last() {
                let name = seg.ident.to_string();
                if targets.contains(&name.as_str()) {
                    matched = true;
                }
            }
            Ok(())
        });
        if matched {
            return true;
        }
    }
    false
}

fn has_dry_run_field(fields: &syn::Fields) -> bool {
    match fields {
        syn::Fields::Named(named) => named
            .named
            .iter()
            .any(|field| field.ident.as_ref().is_some_and(|id| id == "dry_run")),
        _ => false,
    }
}

struct ClapDryRunCollector {
    rel_file: String,
    keys: Vec<String>,
}

impl<'ast> Visit<'ast> for ClapDryRunCollector {
    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        if has_clap_derive(&node.attrs, &["Parser", "Args"]) && has_dry_run_field(&node.fields) {
            self.keys.push(format!("{}::{}", self.rel_file, node.ident));
        }
        syn::visit::visit_item_struct(self, node);
    }

    fn visit_item_enum(&mut self, node: &'ast syn::ItemEnum) {
        if has_clap_derive(&node.attrs, &["Subcommand", "Parser", "Args"]) {
            for variant in &node.variants {
                if has_dry_run_field(&variant.fields) {
                    self.keys.push(format!(
                        "{}::{}::{}",
                        self.rel_file, node.ident, variant.ident
                    ));
                }
            }
        }
        syn::visit::visit_item_enum(self, node);
    }
}

fn collect_clap_dry_run_keys(rel_file: &str, source: &str) -> Vec<String> {
    let syntax = syn::parse_file(source)
        .unwrap_or_else(|err| panic!("failed to parse {rel_file} with syn: {err}"));
    let mut collector = ClapDryRunCollector {
        rel_file: rel_file.to_string(),
        keys: Vec::new(),
    };
    collector.visit_file(&syntax);
    collector.keys
}

fn check_keys_against_registry(
    keys: &BTreeSet<String>,
    cli_source: &str,
    preview_test_body: &str,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    for key in keys {
        if let Some((_, cli_marker, test_marker)) = CLASSIFIED.iter().find(|(k, _, _)| k == key) {
            if !cli_source.contains(cli_marker) {
                errors.push(format!(
                    "classification arm missing in src/cli.rs for `{key}`: expected `{cli_marker}`"
                ));
            }
            if !preview_test_body.contains(test_marker) {
                errors.push(format!(
                    "parse-and-classify test missing in cli::tests::preview_invocations_are_read_only for `{key}`: expected `{test_marker}`"
                ));
            }
        } else if !ACCEPTED.iter().any(|(k, _)| k == key) {
            errors.push(format!(
                "unregistered clap dry_run field `{key}`: classify it as MutationClass::ReadOnly in \
                 src/cli.rs::operation_class_for_command (and add it to CLASSIFIED + \
                 preview_invocations_are_read_only) or register an explicit ACCEPTED exception"
            ));
        }
    }

    for (key, _, _) in CLASSIFIED {
        if !keys.contains(*key) {
            errors.push(format!(
                "CLASSIFIED entry `{key}` no longer exists as a clap dry_run field"
            ));
        }
    }
    for (key, _) in ACCEPTED {
        if !keys.contains(*key) {
            errors.push(format!(
                "ACCEPTED entry `{key}` no longer exists as a clap dry_run field"
            ));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn extract_preview_test_body(cli_source: &str) -> &str {
    let start = cli_source
        .find("async fn preview_invocations_are_read_only()")
        .expect("cli.rs must define preview_invocations_are_read_only");
    let rest = &cli_source[start..];
    let end = rest
        .find("async fn operation_class_for_command_repository_matrix()")
        .unwrap_or(rest.len());
    &rest[..end]
}

#[test]
fn every_dry_run_field_is_registered() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let command_dir = root.join("src/command");
    let mut files = Vec::new();
    walk(&command_dir, &mut files);
    files.sort();

    let cli = fs::read_to_string(root.join("src/cli.rs")).expect("read cli.rs");
    let preview_test_body = extract_preview_test_body(&cli);

    let mut seen: BTreeSet<String> = BTreeSet::new();
    for file in files {
        let rel = file
            .strip_prefix(&command_dir)
            .expect("under src/command")
            .to_string_lossy()
            .replace('\\', "/");
        let text = fs::read_to_string(&file).expect("read command file");
        for key in collect_clap_dry_run_keys(&rel, &text) {
            seen.insert(key);
        }
    }

    if let Err(errors) = check_keys_against_registry(&seen, &cli, preview_test_body) {
        panic!(
            "preview dry-run census guard failed ({} issue(s)):\n{}",
            errors.len(),
            errors.join("\n")
        );
    }
}

#[test]
fn rejects_unregistered_second_dry_run_variant_in_existing_file() {
    let synthetic = r#"
        #[derive(Subcommand, Debug)]
        pub enum AlternatesCommand {
            Prune {
                #[arg(long)]
                dry_run: bool,
            },
            InjectedSecondPreview {
                #[arg(long)]
                dry_run: bool,
            },
        }
    "#;
    let keys: BTreeSet<String> = collect_clap_dry_run_keys("alternates.rs", synthetic)
        .into_iter()
        .collect();
    assert!(keys.contains("alternates.rs::AlternatesCommand::Prune"));
    assert!(keys.contains("alternates.rs::AlternatesCommand::InjectedSecondPreview"));

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cli = fs::read_to_string(root.join("src/cli.rs")).expect("read cli.rs");
    let preview_test_body = extract_preview_test_body(&cli);
    let err = check_keys_against_registry(&keys, &cli, preview_test_body)
        .expect_err("second unregistered dry_run variant in existing file must fail");
    assert!(
        err.iter().any(|msg| {
            msg.contains("alternates.rs::AlternatesCommand::InjectedSecondPreview")
                && msg.contains("operation_class_for_command")
        }),
        "expected actionable hint naming the unregistered variant, got: {err:?}"
    );
}

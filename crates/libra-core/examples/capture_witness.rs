//! Custodian-side `capture_witness` launcher.
//!
//! The business process cannot mint history. This binary is the custodian:
//! it checks a synthetic protected request, binds a localhost socket, and
//! snapshots the approved target itself. It does not read `SQR104_WITNESS_BIN`.

use std::{env, fs, path::PathBuf, process::ExitCode};

use libra_core::storage::capture_witness::{self, WitnessRequest};

fn main() -> ExitCode {
    match run(env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("capture_witness: {error}");
            ExitCode::from(1)
        }
    }
}

fn run(args: Vec<String>) -> Result<(), String> {
    let mut parts = args.splitn(2, |a| a == "--");
    let args = parts.next().unwrap_or_default();
    let child = parts.next();
    if args.is_empty() || args.iter().any(|arg| arg == "--help" || arg == "-h") {
        eprintln!(
            "usage: capture_witness begin --request FILE --custodian DIR\n       capture_witness run --custodian DIR --id ID --operation OP [--child-env FILE] --cwd DIR -- COMMAND...\n       capture_witness freeze --custodian DIR --id ID\n       capture_witness end --custodian DIR --id ID\n       capture_witness revoke --custodian DIR --id ID"
        );
        if args.is_empty() {
            return Err("missing command".to_string());
        }
        return Ok(());
    }
    match args[0].as_str() {
        "begin" => begin(&args[1..]),
        "run" => run_op(&args[1..], child),
        "freeze" => freeze(&args[1..]),
        "end" => end(&args[1..]),
        "revoke" => revoke(&args[1..]),
        _ => Err("unknown capture_witness command".into()),
    }
}

fn flag<'a>(args: &'a [String], name: &str) -> Result<&'a str, String> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].as_str())
        .ok_or_else(|| format!("missing {name}"))
}

/// Business-process environment from the operator's protected `KEY=VALUE` file.
fn read_child_env(path: PathBuf) -> Result<Vec<(String, String)>, String> {
    let text = fs::read_to_string(&path)
        .map_err(|_| "failed to read the child environment file".to_string())?;
    let mut pairs = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("child env line {} is not KEY=VALUE", index + 1));
        };
        if key.is_empty() || key.chars().any(|character| character.is_whitespace()) {
            return Err(format!("child env line {} has an invalid name", index + 1));
        }
        pairs.push((key.to_string(), value.to_string()));
    }
    Ok(pairs)
}

fn begin(args: &[String]) -> Result<(), String> {
    let request_path = flag(args, "--request")?;
    let custodian = PathBuf::from(flag(args, "--custodian")?);
    let bytes = fs::read(request_path).map_err(|_| "cannot read protected request".to_owned())?;
    let request: WitnessRequest =
        serde_json::from_slice(&bytes).map_err(|_| "invalid protected request".to_owned())?;
    let outcome =
        capture_witness::begin(&custodian, &request).map_err(|error| error.to_string())?;
    println!(
        "{}",
        serde_json::json!({
            "registration_id": outcome.registration_id,
            "state": outcome.state,
        })
    );
    Ok(())
}

fn run_op(args: &[String], child: Option<&[String]>) -> Result<(), String> {
    let custodian = PathBuf::from(flag(args, "--custodian")?);
    let id = flag(args, "--id")?.to_string();
    let operation = flag(args, "--operation")?.to_string();
    let command = child.ok_or("run requires -- COMMAND")?;
    let cwd = PathBuf::from(flag(args, "--cwd")?);
    if command.is_empty() {
        return Err("run requires a business command after --".to_string());
    }
    let child_env = match args.iter().position(|arg| arg == "--child-env") {
        Some(index) => read_child_env(PathBuf::from(
            args.get(index + 1).ok_or("--child-env needs a file path")?,
        ))?,
        None => Vec::new(),
    };
    let generation =
        capture_witness::serve_run(&custodian, &id, &operation, command, &child_env, Some(&cwd))
            .map_err(|error| error.to_string())?;
    println!(
        "{}",
        serde_json::json!({
            "registration_id": id,
            "operation": generation.operation,
            "sequence": generation.sequence,
            "digest": generation.digest,
            "state": generation.state,
            "handover_events": generation.handover_events,
        })
    );
    Ok(())
}

fn freeze(args: &[String]) -> Result<(), String> {
    let custodian = PathBuf::from(flag(args, "--custodian")?);
    let id = flag(args, "--id")?;
    let outcome = capture_witness::freeze(&custodian, id).map_err(|error| error.to_string())?;
    println!(
        "{}",
        serde_json::json!({
            "registration_id": outcome.registration_id,
            "head_digest": outcome.head_digest,
            "key_diff_empty": outcome.key_diff_empty,
            "finding_count": outcome.finding_count,
            "bridge_event_seq": outcome.bridge_event_seq,
            "bridge_link_seq": outcome.bridge_link_seq,
        })
    );
    Ok(())
}

fn end(args: &[String]) -> Result<(), String> {
    let custodian = PathBuf::from(flag(args, "--custodian")?);
    let id = flag(args, "--id")?;
    let outcome = capture_witness::end(&custodian, id).map_err(|error| error.to_string())?;
    println!(
        "{}",
        serde_json::json!({
            "registration_id": outcome.registration_id,
            "state": outcome.state,
            "end_digest": outcome.end_digest,
            "preserved_pending": outcome.preserved_pending,
        })
    );
    Ok(())
}

fn revoke(args: &[String]) -> Result<(), String> {
    let custodian = PathBuf::from(flag(args, "--custodian")?);
    let id = flag(args, "--id")?;
    capture_witness::revoke(&custodian, id).map_err(|error| error.to_string())?;
    println!(
        "{}",
        serde_json::json!({
            "registration_id": id,
            "state": "revoked",
        })
    );
    Ok(())
}

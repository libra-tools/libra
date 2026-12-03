//! `libra agent mcp` — repository MCP server (plan-20261019 MC-01, MC-06, MC-07).
//!
//! `--stdio` serves legacy MCP (`2025-11-25` / `2025-06-18`) as newline-delimited
//! JSON-RPC 2.0. stdout carries only JSON-RPC messages.

use std::sync::Arc;

use clap::Args;
use tokio::io::{BufReader, stdin, stdout};

use crate::{
    internal::ai::mcp_server::{
        session::{
            DEFAULT_READONLY_ACTOR, McpWriteSession, WriteSessionOpenError, validate_actor,
            writes_supported_on_platform,
        },
        stdio::{McpServeOptions, serve_with_options},
    },
    utils::{
        error::{CliError, CliResult},
        output::OutputConfig,
    },
};

#[derive(Args, Debug)]
pub struct McpArgs {
    /// Serve MCP on stdin/stdout. Equivalent to `--transport stdio`.
    #[arg(long)]
    pub stdio: bool,

    /// Transport name. `stdio` matches `--stdio`. `http` is not available yet.
    #[arg(long, value_name = "stdio|http")]
    pub transport: Option<String>,

    /// Enable MCP write tools (Unix only; requires explicit `--actor`).
    #[arg(long)]
    pub allow_write: bool,

    /// Stable actor identity for MCP write sessions and actor-scoped checkpoint reads.
    /// Required when `--allow-write` is set; defaults to `mcp` for read-only servers.
    #[arg(long, value_name = "ACTOR")]
    pub actor: Option<String>,

    /// Internal read-tool worker. Not part of the public command surface.
    #[arg(long, hide = true)]
    pub read_worker: bool,
}

pub async fn execute_safe(args: McpArgs, _output: &OutputConfig) -> CliResult<()> {
    super::bridge_adapter::ensure_bridge_vcs_port_registered();
    match selected_transport(&args)? {
        Transport::Stdio => {
            let options = prepare_serve_options(&args).await?;
            let reader = BufReader::new(stdin());
            let writer = stdout();
            serve_with_options(reader, writer, options)
                .await
                .map_err(|error| {
                    CliError::fatal(format!(
                        "libra agent mcp: fatal I/O error on the stdio transport: {error}"
                    ))
                })?;
            Ok(())
        }
    }
}

async fn prepare_serve_options(args: &McpArgs) -> CliResult<McpServeOptions> {
    if args.allow_write {
        if !writes_supported_on_platform(cfg!(unix)) {
            return Err(usage(
                "libra agent mcp: --allow-write is only supported on Unix platforms",
            ));
        }
        let Some(actor) = args.actor.as_deref() else {
            return Err(usage(
                "libra agent mcp: --allow-write requires an explicit --actor <name>",
            ));
        };
        if !validate_actor(actor) {
            return Err(usage(format!(
                "libra agent mcp: --actor '{actor}' must match [A-Za-z0-9._-]{{1,64}}"
            )));
        }
        let storage = crate::utils::util::try_get_storage_path(None)
            .map_err(|_| CliError::repo_not_found())?;
        let session = McpWriteSession::open(storage, actor.to_string())
            .await
            .map_err(|err| match err {
                WriteSessionOpenError::Usage(msg) => usage(msg),
                WriteSessionOpenError::Fatal(msg) => CliError::fatal(msg),
            })?;
        return Ok(McpServeOptions {
            actor: actor.to_string(),
            write_session: Some(Arc::new(session)),
        });
    }

    let actor = match args.actor.as_deref() {
        Some(actor) => {
            if !validate_actor(actor) {
                return Err(usage(format!(
                    "libra agent mcp: --actor '{actor}' must match [A-Za-z0-9._-]{{1,64}}"
                )));
            }
            actor.to_string()
        }
        None => DEFAULT_READONLY_ACTOR.to_string(),
    };
    Ok(McpServeOptions {
        actor,
        write_session: None,
    })
}

enum Transport {
    Stdio,
}

fn selected_transport(args: &McpArgs) -> Result<Transport, CliError> {
    match (args.stdio, args.transport.as_deref()) {
        (false, None) => Err(usage(
            "libra agent mcp requires --stdio or --transport stdio",
        )),
        (true, None) | (false, Some("stdio")) | (true, Some("stdio")) => Ok(Transport::Stdio),
        (_, Some("http")) => Err(usage(
            "libra agent mcp: HTTP transport is not available; use --stdio",
        )),
        (stdio, Some(other)) => {
            let with_stdio = if stdio { " and --stdio" } else { "" };
            Err(usage(format!(
                "libra agent mcp: unknown --transport {other}{with_stdio}; use stdio"
            )))
        }
    }
}

fn usage(message: impl Into<String>) -> CliError {
    CliError::command_usage(message)
}

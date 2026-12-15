//! `libra agent mcp` — repository MCP server (plan-20261019 MC-01, MC-06, MC-07,
//! MC-13, MC-17, MC-14).
//!
//! `--stdio` serves legacy (`2025-11-25` / `2025-06-18`) and modern (`2026-07-28`)
//! MCP as newline-delimited JSON-RPC 2.0 on stdin/stdout. stdout carries only
//! JSON-RPC messages.
//!
//! `--transport http` serves the same protocol core over loopback-only Streamable
//! HTTP (`POST /mcp`) on Unix platforms with CSPRNG bearer tokens written to
//! `--token-out`, strict `Host`/`Origin` validation, bounded connection and
//! execution admission, and SIGTERM graceful shutdown.

use std::{path::PathBuf, sync::Arc};

use clap::Args;
use tokio::io::{BufReader, stdin, stdout};

use crate::{
    internal::ai::mcp_server::{
        http::{
            HTTP_DEFAULT_LISTEN, HttpServeConfig, HttpServeError, http_supported_on_platform,
            parse_loopback_listen_addr, serve_http,
        },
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

    /// Transport name (`stdio` or `http`). `stdio` matches `--stdio`; `http` is Unix-only and binds loopback only.
    #[arg(long, value_name = "stdio|http")]
    pub transport: Option<String>,

    /// Loopback IP:port to bind when `--transport http` is used (default `127.0.0.1:0`). Hostnames and non-loopback addresses are rejected.
    #[arg(long, value_name = "ADDR")]
    pub listen: Option<String>,

    /// Path where the HTTP server writes its freshly minted 256-bit bearer token (mode 0600; rotated on each start). Required for `--transport http`.
    #[arg(long = "token-out", value_name = "PATH")]
    pub token_out: Option<PathBuf>,

    /// Additional `Host` header value allowed on HTTP requests (repeatable, for a reverse proxy hostname). Loopback hosts are always allowed.
    #[arg(long = "allowed-host", value_name = "HOST")]
    pub allowed_host: Vec<String>,

    /// Allowed `Origin` header value on HTTP requests (repeatable). Requests with any other `Origin` are rejected with 403.
    #[arg(long = "allowed-origin", value_name = "ORIGIN")]
    pub allowed_origin: Vec<String>,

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
            reject_http_only_flags_for_stdio(&args)?;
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
        Transport::Http => {
            let config = prepare_http_config(&args)?;
            serve_http(config).await.map_err(|err| match err {
                HttpServeError::Usage(msg) => usage(msg),
                HttpServeError::Fatal(msg) => CliError::fatal(msg),
            })?;
            Ok(())
        }
    }
}

fn reject_http_only_flags_for_stdio(args: &McpArgs) -> CliResult<()> {
    if args.listen.is_some()
        || args.token_out.is_some()
        || !args.allowed_host.is_empty()
        || !args.allowed_origin.is_empty()
    {
        return Err(usage(
            "libra agent mcp: --listen, --token-out, --allowed-host, and --allowed-origin require --transport http",
        ));
    }
    Ok(())
}

fn validate_write_and_actor(args: &McpArgs) -> CliResult<String> {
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
        return Ok(actor.to_string());
    }

    match args.actor.as_deref() {
        Some(actor) => {
            if !validate_actor(actor) {
                return Err(usage(format!(
                    "libra agent mcp: --actor '{actor}' must match [A-Za-z0-9._-]{{1,64}}"
                )));
            }
            Ok(actor.to_string())
        }
        None => Ok(DEFAULT_READONLY_ACTOR.to_string()),
    }
}

fn prepare_http_config(args: &McpArgs) -> CliResult<HttpServeConfig> {
    if !http_supported_on_platform(cfg!(unix)) {
        return Err(usage(
            "libra agent mcp: --transport http is only supported on Unix platforms",
        ));
    }
    let raw_listen = args.listen.as_deref().unwrap_or(HTTP_DEFAULT_LISTEN);
    let listen_addr = parse_loopback_listen_addr(raw_listen).map_err(usage)?;
    let Some(token_out) = args.token_out.clone() else {
        return Err(usage(
            "libra agent mcp: --transport http requires --token-out <path>",
        ));
    };
    let actor = validate_write_and_actor(args)?;
    let storage_path =
        crate::utils::util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;

    Ok(HttpServeConfig {
        listen_addr,
        token_out,
        allowed_hosts: args.allowed_host.clone(),
        allowed_origins: args.allowed_origin.clone(),
        actor,
        allow_write: args.allow_write,
        storage_path,
    })
}

async fn prepare_serve_options(args: &McpArgs) -> CliResult<McpServeOptions> {
    let actor = validate_write_and_actor(args)?;
    if args.allow_write {
        let storage = crate::utils::util::try_get_storage_path(None)
            .map_err(|_| CliError::repo_not_found())?;
        let session = McpWriteSession::open(storage, actor.clone())
            .await
            .map_err(|err| match err {
                WriteSessionOpenError::Usage(msg) => usage(msg),
                WriteSessionOpenError::Fatal(msg) => CliError::fatal(msg),
            })?;
        return Ok(McpServeOptions {
            actor,
            write_session: Some(Arc::new(session)),
        });
    }

    Ok(McpServeOptions {
        actor,
        write_session: None,
    })
}

enum Transport {
    Stdio,
    Http,
}

fn selected_transport(args: &McpArgs) -> Result<Transport, CliError> {
    match (args.stdio, args.transport.as_deref()) {
        (false, None) => Err(usage(
            "libra agent mcp requires --stdio or --transport <stdio|http>",
        )),
        (true, None) | (false, Some("stdio")) | (true, Some("stdio")) => Ok(Transport::Stdio),
        (false, Some("http")) => Ok(Transport::Http),
        (true, Some("http")) => Err(usage(
            "libra agent mcp: --stdio cannot be combined with --transport http",
        )),
        (stdio, Some(other)) => {
            let with_stdio = if stdio { " and --stdio" } else { "" };
            Err(usage(format!(
                "libra agent mcp: unknown --transport {other}{with_stdio}; use stdio or http"
            )))
        }
    }
}

fn usage(message: impl Into<String>) -> CliError {
    CliError::command_usage(message)
}

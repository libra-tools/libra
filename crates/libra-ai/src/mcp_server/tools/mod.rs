//! MCP tool registry.
//!
//! A tool cannot be registered without an input schema, a success output
//! schema (the error schema is attached here), a conformance fixture, and an
//! invoke function (GC-MC-10).

use std::path::Path;

use serde_json::Value;

mod checkpoint;
mod commit;
mod repo;
mod trace;
pub mod workspace;

use super::{
    output::EnvelopeOutcome,
    protocol::{
        ToolInvokeError, output_schema_with_error, tool_error_result, tool_success_result,
        value_matches_schema,
    },
    session::{DEFAULT_READONLY_ACTOR, McpWriteSession},
};

/// Optional post-redaction / post-truncation callback invoked by the MCP
/// result envelope before re-measuring the full JSON-RPC response (MC-34).
pub type ToolFinalizeFn = fn(EnvelopeOutcome, &mut Value, &Value);

/// Server-derived read execution context passed into read tools.
#[derive(Debug, Clone, Copy)]
pub struct ToolContext<'a> {
    pub actor: &'a str,
}

pub struct ToolFixture {
    pub success_arguments: Value,
    pub error_arguments: Value,
    cleanup: Option<Box<dyn FnOnce() + Send>>,
}

impl ToolFixture {
    pub fn new(success_arguments: Value, error_arguments: Value) -> Self {
        Self {
            success_arguments,
            error_arguments,
            cleanup: None,
        }
    }

    pub fn with_cleanup(
        success_arguments: Value,
        error_arguments: Value,
        cleanup: impl FnOnce() + Send + 'static,
    ) -> Self {
        Self {
            success_arguments,
            error_arguments,
            cleanup: Some(Box::new(cleanup)),
        }
    }
}

impl Drop for ToolFixture {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub output_schema: Value,
    pub annotations: Value,
    pub read_only: bool,
    fixture: fn(&Path) -> ToolFixture,
    invoke: fn(&ToolContext<'_>, &Value) -> Result<Value, ToolInvokeError>,
    finalize: Option<ToolFinalizeFn>,
}

fn write_tool_requires_session(
    _ctx: &ToolContext<'_>,
    _arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    Err(ToolInvokeError::denied(
        "write tool requires an active --allow-write session",
    ))
}

impl Tool {
    /// Register one read-only tool. `success_schema` is the non-error branch;
    /// the shared tool-error schema is always added, so a caller cannot omit it.
    pub fn declare(
        name: &'static str,
        description: &'static str,
        input_schema: Value,
        success_schema: Value,
        fixture: fn(&Path) -> ToolFixture,
        invoke: fn(&ToolContext<'_>, &Value) -> Result<Value, ToolInvokeError>,
    ) -> Self {
        Self {
            name,
            description,
            input_schema,
            output_schema: output_schema_with_error(success_schema),
            annotations: serde_json::json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true
            }),
            read_only: true,
            fixture,
            invoke,
            finalize: None,
        }
    }

    /// Attach a post-redaction / post-truncation envelope finalize callback (MC-34).
    pub fn with_finalize(mut self, finalize: ToolFinalizeFn) -> Self {
        self.finalize = Some(finalize);
        self
    }

    /// Register one write tool (only exposed when `--allow-write` is enabled).
    pub fn declare_write(
        name: &'static str,
        description: &'static str,
        input_schema: Value,
        success_schema: Value,
        fixture: fn(&Path) -> ToolFixture,
    ) -> Self {
        Self {
            name,
            description,
            input_schema,
            output_schema: output_schema_with_error(success_schema),
            annotations: serde_json::json!({
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true
            }),
            read_only: false,
            fixture,
            invoke: write_tool_requires_session,
            finalize: None,
        }
    }

    pub fn fixture(&self, repo: &Path) -> ToolFixture {
        (self.fixture)(repo)
    }

    pub fn invoke(&self, arguments: &Value) -> Result<Value, ToolInvokeError> {
        let ctx = ToolContext {
            actor: DEFAULT_READONLY_ACTOR,
        };
        (self.invoke)(&ctx, arguments)
    }
}

/// Registered read-only tools (default mode without `--allow-write`).
pub fn registered_tools() -> Vec<Tool> {
    registered_tools_for_mode(false)
}

/// Registered tools for the active write mode, sorted deterministically by name.
pub fn registered_tools_for_mode(allow_write: bool) -> Vec<Tool> {
    let mut tools: Vec<Tool> = vec![
        checkpoint::checkpoint_list_tool(),
        checkpoint::checkpoint_show_tool(),
        repo::diff_tool(),
        repo::status_tool(),
        trace::trace_checkpoint_list_tool(),
        trace::trace_checkpoint_show_tool(),
        trace::trace_session_list_tool(),
        trace::trace_session_show_tool(),
        workspace::workspace_list_tool(),
        workspace::workspace_show_tool(),
    ];
    if allow_write {
        tools.push(checkpoint::checkpoint_create_tool());
        tools.push(commit::commit_tool());
        tools.push(workspace::workspace_claim_tool());
        tools.push(workspace::workspace_release_tool());
        tools.push(workspace::workspace_renew_tool());
    }
    #[cfg(debug_assertions)]
    if std::env::var("LIBRA_TEST").ok().as_deref() == Some("1") {
        tools.push(echo_tool());
        tools.push(blob_tool());
        tools.push(sleep_tool());
        tools.push(block_tool());
        tools.push(hash_kind_tool());
        tools.push(alloc_tool());
        tools.push(status_pause_tool());
        tools.push(bounded_diff_tool());
        tools.push(finalize_test_tool());
        if allow_write {
            tools.push(test_repo_write_tool());
        }
    }
    tools.sort_by(|left, right| left.name.cmp(right.name));
    tools
}

/// Look up the optional envelope `finalize` callback for `name` (MC-34).
pub fn finalize_fn_for_tool(name: &str, allow_write: bool) -> Option<ToolFinalizeFn> {
    registered_tools_for_mode(allow_write)
        .into_iter()
        .find(|tool| tool.name == name)
        .and_then(|tool| tool.finalize)
}

pub fn tools_list_wire() -> Vec<Value> {
    tools_list_wire_for_mode(false)
}

pub fn tools_list_wire_for_mode(allow_write: bool) -> Vec<Value> {
    registered_tools_for_mode(allow_write)
        .iter()
        .map(|tool| {
            serde_json::json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool.input_schema,
                "outputSchema": tool.output_schema,
                "annotations": tool.annotations
            })
        })
        .collect()
}

/// Run one tool in default read-only mode.
pub fn call_tool(name: &str, arguments: &Value) -> Result<Value, String> {
    call_tool_with_context(name, arguments, DEFAULT_READONLY_ACTOR, None)
}

/// Run one tool the way `tools/call` does.
///
/// Unknown names (including write tools when `--allow-write` is off) are
/// protocol errors (`Err`). Schema failures and invoke failures are tool
/// results (`Ok` with `isError: true`).
pub fn call_tool_with_context(
    name: &str,
    arguments: &Value,
    actor: &str,
    write_session: Option<&McpWriteSession>,
) -> Result<Value, String> {
    let allow_write = write_session.is_some();
    let Some(tool) = registered_tools_for_mode(allow_write)
        .into_iter()
        .find(|tool| tool.name == name)
    else {
        return Err(format!(
            "unknown MCP tool {name}; call tools/list for the tools this server exposes"
        ));
    };
    if !value_matches_schema(arguments, &tool.input_schema) {
        return Ok(tool_error_result(
            "LBR-AGENT-027",
            "arguments do not match this tool's input schema",
            false,
        ));
    }
    if tool.read_only {
        return super::exec::execute_read_tool_for_actor(name, arguments, actor);
    }
    let Some(session) = write_session else {
        return Err(format!(
            "unknown MCP tool {name}; call tools/list for the tools this server exposes"
        ));
    };
    match session.run_write_tool(name, arguments) {
        Ok(structured) => Ok(tool_success_result(&structured)),
        Err(error) => Ok(error.to_tool_error_result()),
    }
}

/// Invoke a read tool inside the read worker with the default read-only actor.
pub fn invoke_in_worker(name: &str, arguments: &Value) -> Result<Value, ToolInvokeError> {
    invoke_in_worker_with_actor(name, arguments, DEFAULT_READONLY_ACTOR)
}

/// Invoke a read tool inside the read worker with a server-trusted `actor`.
pub fn invoke_in_worker_with_actor(
    name: &str,
    arguments: &Value,
    actor: &str,
) -> Result<Value, ToolInvokeError> {
    let Some(tool) = registered_tools_for_mode(false)
        .into_iter()
        .find(|tool| tool.name == name)
    else {
        return Err(ToolInvokeError::invalid_params(format!(
            "unknown MCP tool {name}; call tools/list for the tools this server exposes"
        )));
    };
    if !value_matches_schema(arguments, &tool.input_schema) {
        return Err(ToolInvokeError::invalid_params(
            "arguments do not match this tool's input schema",
        ));
    }
    let ctx = ToolContext { actor };
    (tool.invoke)(&ctx, arguments)
}

#[cfg(debug_assertions)]
fn test_repo_write_tool() -> Tool {
    Tool::declare_write(
        "libra_test_repo_write",
        "Test-only write tool holding the MCP repo write lock and committing against expected_head. Hidden unless LIBRA_TEST=1 and --allow-write.",
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["operation_id", "expected_head"],
            "properties": {
                "operation_id": {"type": "string"},
                "expected_head": {"type": "string"},
                "stall": {"type": "boolean"},
                "message": {"type": "string"}
            }
        }),
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["commit", "operation_id"],
            "properties": {
                "commit": {"type": "string"},
                "operation_id": {"type": "string"}
            }
        }),
        test_repo_write_fixture,
    )
}

#[cfg(debug_assertions)]
fn test_repo_write_fixture(_repo: &Path) -> ToolFixture {
    // Success arguments require the live HEAD OID of the fixture repo; the
    // conformance runner populates HEAD when testing write tools.
    ToolFixture::new(
        serde_json::json!({"operation_id": "conformance-rw-1", "expected_head": "__HEAD__"}),
        serde_json::json!({"operation_id": "bad~op", "expected_head": "0000000000000000000000000000000000000000"}),
    )
}

#[cfg(debug_assertions)]
fn echo_tool() -> Tool {
    Tool::declare(
        "libra_test_echo",
        "Test-only tool that returns its arguments. Hidden unless LIBRA_TEST=1.",
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["text"],
            "properties": {"text": {"type": "string"}}
        }),
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["text"],
            "properties": {"text": {"type": "string"}}
        }),
        echo_fixture,
        echo_invoke,
    )
}

#[cfg(debug_assertions)]
fn echo_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(
        serde_json::json!({"text": "ok"}),
        serde_json::json!({"text": "ok", "extra": true}),
    )
}

#[cfg(debug_assertions)]
fn echo_invoke(_ctx: &ToolContext<'_>, arguments: &Value) -> Result<Value, ToolInvokeError> {
    Ok(arguments.clone())
}

#[cfg(debug_assertions)]
fn blob_tool() -> Tool {
    Tool::declare(
        "libra_test_blob",
        "Test-only tool that returns a string of the requested length. Hidden unless LIBRA_TEST=1.",
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["bytes"],
            "properties": {"bytes": {"type": "integer"}}
        }),
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["len", "data"],
            "properties": {
                "len": {"type": "integer"},
                "data": {"type": "string"}
            }
        }),
        blob_fixture,
        blob_invoke,
    )
}

#[cfg(debug_assertions)]
fn blob_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(
        serde_json::json!({"bytes": 1}),
        serde_json::json!({"bytes": -1}),
    )
}

#[cfg(debug_assertions)]
fn blob_invoke(_ctx: &ToolContext<'_>, arguments: &Value) -> Result<Value, ToolInvokeError> {
    let bytes = arguments
        .get("bytes")
        .and_then(Value::as_i64)
        .ok_or_else(|| ToolInvokeError::invalid_params("bytes must be an integer"))?;
    if !(0..=200_000).contains(&bytes) {
        return Err(ToolInvokeError::invalid_params(
            "bytes must be from 0 through 200000",
        ));
    }
    let len = usize::try_from(bytes)
        .map_err(|_| ToolInvokeError::invalid_params("bytes must be from 0 through 200000"))?;
    Ok(serde_json::json!({
        "len": bytes,
        "data": "a".repeat(len),
    }))
}

#[cfg(debug_assertions)]
fn sleep_tool() -> Tool {
    Tool::declare(
        "libra_test_sleep",
        "Test-only tool that sleeps for the requested milliseconds. Hidden unless LIBRA_TEST=1.",
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["ms"],
            "properties": {"ms": {"type": "integer"}}
        }),
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["slept_ms"],
            "properties": {"slept_ms": {"type": "integer"}}
        }),
        sleep_fixture,
        sleep_invoke,
    )
}

#[cfg(debug_assertions)]
fn sleep_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(serde_json::json!({"ms": 0}), serde_json::json!({"ms": -1}))
}

#[cfg(debug_assertions)]
fn sleep_invoke(_ctx: &ToolContext<'_>, arguments: &Value) -> Result<Value, ToolInvokeError> {
    let ms = arguments
        .get("ms")
        .and_then(Value::as_i64)
        .ok_or_else(|| ToolInvokeError::invalid_params("ms must be an integer"))?;
    if !(0..=120_000).contains(&ms) {
        return Err(ToolInvokeError::invalid_params(
            "ms must be from 0 through 120000",
        ));
    }
    let duration_ms = u64::try_from(ms)
        .map_err(|_| ToolInvokeError::invalid_params("ms must be from 0 through 120000"))?;
    std::thread::sleep(std::time::Duration::from_millis(duration_ms));
    Ok(serde_json::json!({"slept_ms": ms}))
}

#[cfg(debug_assertions)]
fn block_tool() -> Tool {
    Tool::declare(
        "libra_test_block",
        "Test-only tool that blocks inside the read worker. Hidden unless LIBRA_TEST=1.",
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["pid_file"],
            "properties": {"pid_file": {"type": "string"}}
        }),
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["pid"],
            "properties": {"pid": {"type": "integer"}}
        }),
        block_fixture,
        block_invoke,
    )
}

#[cfg(debug_assertions)]
fn block_fixture(repo: &Path) -> ToolFixture {
    let pid_file = repo.join("block.pid");
    ToolFixture::new(
        serde_json::json!({"pid_file": pid_file.display().to_string()}),
        serde_json::json!({"pid_file": 1}),
    )
}

#[cfg(debug_assertions)]
fn block_invoke(_ctx: &ToolContext<'_>, arguments: &Value) -> Result<Value, ToolInvokeError> {
    let path = arguments
        .get("pid_file")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolInvokeError::invalid_params("pid_file must be a string"))?;
    let pid = std::process::id();
    std::fs::write(path, pid.to_string())
        .map_err(|_| ToolInvokeError::internal("pid file could not be written"))?;
    // Exec tests set this so a descendant outside the worker process group
    // keeps stdout open after the worker is killed.
    #[cfg(unix)]
    if std::env::var("LIBRA_MCP_TEST_HOLD_STDOUT").ok().as_deref() == Some("1") {
        spawn_stdout_holder(path);
    }
    // The conformance fixture must return. Exec tests set this to hold the slot.
    if std::env::var("LIBRA_MCP_TEST_BLOCK").ok().as_deref() == Some("1") {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }
    Ok(serde_json::json!({"pid": pid}))
}

/// Fork a child that leaves the worker's process group and inherits stdout.
///
/// The child only calls libc. It must not return into the multi-threaded
/// runtime that `fork` duplicated.
#[cfg(all(debug_assertions, unix))]
fn spawn_stdout_holder(pid_file: &str) {
    // SAFETY: this runs only in the debug test tool. The child calls `setpgid`
    // and `sleep` and does not return into the multi-threaded runtime.
    let child = unsafe { libc::fork() };
    if child == 0 {
        // SAFETY: this is the forked child. It must not run Rust destructors.
        unsafe {
            libc::setpgid(0, 0);
            loop {
                libc::sleep(3600);
            }
        }
    }
    if child <= 0 {
        return;
    }
    let started = std::time::Instant::now();
    while started.elapsed() < std::time::Duration::from_secs(2) {
        // SAFETY: `child` is the pid just returned by `fork`.
        let pgid = unsafe { libc::getpgid(child) };
        if pgid == child {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let _ = std::fs::write(format!("{pid_file}.hold"), child.to_string());
}

#[cfg(debug_assertions)]
fn hash_kind_tool() -> Tool {
    Tool::declare(
        "libra_test_hash_kind",
        "Test-only tool that returns the worker hash kind. Hidden unless LIBRA_TEST=1.",
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {}
        }),
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["hash_kind"],
            "properties": {"hash_kind": {"type": "string"}}
        }),
        hash_kind_fixture,
        hash_kind_invoke,
    )
}

#[cfg(debug_assertions)]
fn hash_kind_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(serde_json::json!({}), serde_json::json!({"extra": true}))
}

#[cfg(debug_assertions)]
fn hash_kind_invoke(_ctx: &ToolContext<'_>, _arguments: &Value) -> Result<Value, ToolInvokeError> {
    Ok(serde_json::json!({
        "hash_kind": crate::internal::object_format::as_str(git_internal::hash::get_hash_kind())
    }))
}

#[cfg(debug_assertions)]
fn alloc_tool() -> Tool {
    Tool::declare(
        "libra_test_alloc",
        "Test-only tool that allocates and holds memory inside the read worker.",
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["mb", "pid_file"],
            "properties": {
                "mb": {"type": "integer"},
                "pid_file": {"type": "string"}
            }
        }),
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["allocated_mb"],
            "properties": {"allocated_mb": {"type": "integer"}}
        }),
        alloc_fixture,
        alloc_invoke,
    )
}

#[cfg(debug_assertions)]
fn alloc_fixture(repo: &Path) -> ToolFixture {
    let pid_file = repo.join("alloc.pid");
    ToolFixture::new(
        serde_json::json!({"mb": 1, "pid_file": pid_file.display().to_string()}),
        serde_json::json!({"mb": -1}),
    )
}

#[cfg(debug_assertions)]
fn alloc_invoke(_ctx: &ToolContext<'_>, arguments: &Value) -> Result<Value, ToolInvokeError> {
    let mb = arguments
        .get("mb")
        .and_then(Value::as_i64)
        .ok_or_else(|| ToolInvokeError::invalid_params("mb must be an integer"))?;
    if !(0..=4096).contains(&mb) {
        return Err(ToolInvokeError::invalid_params(
            "mb must be from 0 through 4096",
        ));
    }
    let path = arguments
        .get("pid_file")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolInvokeError::invalid_params("pid_file must be a string"))?;
    std::fs::write(path, std::process::id().to_string())
        .map_err(|_| ToolInvokeError::internal("pid file could not be written"))?;
    let total_bytes = (mb as usize).saturating_mul(1024 * 1024);
    let chunk_bytes = 8 * 1024 * 1024;
    let configured_limit = std::env::var("LIBRA_MCP_TEST_WORKER_MEM_MB")
        .ok()
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(512)
        .saturating_mul(1024 * 1024);
    let steps = total_bytes.div_ceil(chunk_bytes);
    let mut held = Vec::with_capacity(steps);
    let mut allocated = 0usize;
    for index in 0..steps {
        let size = chunk_bytes.min(total_bytes - index * chunk_bytes);
        if allocated.saturating_add(size) > configured_limit {
            #[cfg(unix)]
            unsafe {
                libc::raise(libc::SIGKILL);
            }
            #[cfg(windows)]
            std::process::exit(0xC000_0017u32 as i32);
            #[cfg(not(windows))]
            return Err(ToolInvokeError::internal(
                "allocation exceeded the read worker memory limit",
            ));
        }
        let mut buf = Vec::<u8>::new();
        if buf.try_reserve_exact(size).is_err() {
            #[cfg(unix)]
            unsafe {
                libc::raise(libc::SIGKILL);
            }
            #[cfg(windows)]
            std::process::exit(0xC000_0017u32 as i32);
            #[cfg(not(windows))]
            return Err(ToolInvokeError::internal(
                "allocation exceeded the read worker memory limit",
            ));
        }
        buf.resize(size, 0xA5);
        allocated = allocated.saturating_add(size);
        held.push(buf);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    std::mem::forget(held);
    Ok(serde_json::json!({"allocated_mb": mb}))
}

#[cfg(debug_assertions)]
fn status_pause_tool() -> Tool {
    Tool::declare(
        "libra_test_status",
        "Test-only tool that runs a status worktree scan inside the read worker.",
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {}
        }),
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["ran"],
            "properties": {"ran": {"type": "boolean"}}
        }),
        status_pause_fixture,
        status_pause_invoke,
    )
}

#[cfg(debug_assertions)]
fn status_pause_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(serde_json::json!({}), serde_json::json!({"extra": true}))
}

#[cfg(debug_assertions)]
fn status_pause_invoke(
    _ctx: &ToolContext<'_>,
    _arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    use crate::internal::worktree_io::{
        default_worktree_io,
        protocol::{IoRequest, path_to_bytes},
    };

    let root =
        std::env::current_dir().map_err(|error| ToolInvokeError::internal(error.to_string()))?;
    let request = IoRequest::ReadDir {
        path: Vec::new(),
        root: path_to_bytes(&root),
        remaining: 8,
        checkpoint_every: 1,
    };
    // The in-process executor pauses here when the MCP status-pause seam is set.
    default_worktree_io()
        .submit(
            request,
            b"status".to_vec(),
            std::time::Duration::from_secs(30),
        )
        .map_err(|error| ToolInvokeError::internal(error.to_string()))?;
    Ok(serde_json::json!({"ran": true}))
}

#[cfg(debug_assertions)]
fn bounded_diff_tool() -> Tool {
    Tool::declare(
        "libra_test_bounded_diff",
        "Test-only tool that runs bounded MCP diff inside the read worker. Hidden unless LIBRA_TEST=1.",
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "mode": {"type": "string", "enum": ["working_tree", "staged"]},
                "limit": {"type": "integer"}
            }
        }),
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["mode", "files_changed", "files"],
            "properties": {
                "mode": {"type": "string"},
                "old_ref": {"type": ["string", "null"]},
                "new_ref": {"type": ["string", "null"]},
                "files_changed": {"type": "integer"},
                "insertions": {"type": "integer"},
                "deletions": {"type": "integer"},
                "limit": {"type": "integer"},
                "files_omitted": {"type": "integer"},
                "files": {"type": "array"}
            }
        }),
        bounded_diff_fixture,
        bounded_diff_invoke,
    )
}

#[cfg(debug_assertions)]
fn bounded_diff_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(
        serde_json::json!({"mode": "working_tree"}),
        serde_json::json!({"mode": "invalid"}),
    )
}

#[cfg(debug_assertions)]
fn bounded_diff_invoke(
    _ctx: &ToolContext<'_>,
    arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    use crate::internal::ai::agent_bridge::vcs::{DiffMode, diff_data_bounded};

    let mode_str = arguments
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("working_tree");
    let mode = match mode_str {
        "working_tree" | "worktree" => DiffMode::Worktree,
        "staged" => DiffMode::Staged,
        other => {
            return Err(ToolInvokeError::invalid_params(format!(
                "invalid mode '{other}'"
            )));
        }
    };
    let limit = arguments
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| usize::try_from(v).unwrap_or(100))
        .unwrap_or(500);
    let result = repo::run_async_preserving_hash_kind(move || async move {
        diff_data_bounded(mode, None, Vec::new(), limit, None)
            .await
            .map_err(|error| ToolInvokeError {
                stable_code: error.stable_code,
                message: error.message,
                retryable: error.retryable,
                reason: None,
            })
    })?;
    Ok(result.0)
}

#[cfg(debug_assertions)]
fn finalize_test_tool() -> Tool {
    Tool::declare(
        "libra_test_finalize",
        "Test-only tool exercising envelope EnvelopeOutcome reporting and post-finalize re-measurement (MC-34). Hidden unless LIBRA_TEST=1.",
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "text": {"type": "string"},
                "pad": {"type": "integer"},
                "files": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["path", "patch", "patch_omitted"],
                        "properties": {
                            "path": {"type": "string"},
                            "patch": {"type": ["string", "null"]},
                            "patch_omitted": {"type": "boolean"},
                            "omitted_reason": {"type": "string"}
                        }
                    }
                }
            }
        }),
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["text", "outcome", "pad"],
            "properties": {
                "text": {"type": "string"},
                "pad": {"type": "string"},
                "truncated": {"type": "boolean"},
                "files": {"type": "array"},
                "outcome": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["redacted", "truncated"],
                    "properties": {
                        "redacted": {"type": "boolean"},
                        "truncated": {"type": "boolean"}
                    }
                }
            }
        }),
        finalize_test_fixture,
        finalize_test_invoke,
    )
    .with_finalize(finalize_test_finalize)
}

#[cfg(debug_assertions)]
fn finalize_test_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(
        serde_json::json!({"text": "clean", "pad": 0}),
        serde_json::json!({"pad": -1}),
    )
}

#[cfg(debug_assertions)]
fn finalize_test_invoke(
    _ctx: &ToolContext<'_>,
    arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    let text = arguments
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let pad = arguments.get("pad").and_then(Value::as_i64).unwrap_or(0);
    if !(0..=262_144).contains(&pad) {
        return Err(ToolInvokeError::invalid_params(
            "pad must be from 0 through 262144",
        ));
    }
    let mut payload = serde_json::json!({
        "text": text,
        "pad": "",
        "outcome": {
            "redacted": false,
            "truncated": false
        }
    });
    if let Some(files) = arguments.get("files").cloned()
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("files".to_string(), files);
        obj.insert("truncated".to_string(), Value::Bool(false));
    }
    Ok(payload)
}

#[cfg(debug_assertions)]
fn finalize_test_finalize(outcome: EnvelopeOutcome, structured: &mut Value, arguments: &Value) {
    let pad = arguments
        .get("pad")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(0);
    if let Some(obj) = structured.as_object_mut() {
        obj.insert(
            "outcome".to_string(),
            serde_json::json!({
                "redacted": outcome.redacted,
                "truncated": outcome.truncated,
            }),
        );
        obj.insert("pad".to_string(), Value::String("x".repeat(pad)));
    }
}

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use argon2::{Argon2, PasswordHash, PasswordVerifier};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderMap, HeaderValue, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Map, Value, json};
use subtle::ConstantTimeEq;

use crate::{
    VERSION,
    config::Config,
    db::{Database, Terminal, Workspace, canonical_workspace_path},
    terminal::TerminalManager,
};

const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
const MAX_REQUEST_BYTES: usize = 128 * 1024;
const MAX_WRITE_BYTES: usize = 64 * 1024;
const MAX_CAPTURE_BYTES: usize = 256 * 1024;
const MAX_CAPTURE_LINES: u64 = 1_000;
const READ_WORDS: usize = 1_000;
const MAX_READ_BYTES: usize = 8 * 1024;
const FILE_TOOL_NAMES: [&str; 2] = ["get_textfiles", "get_audios"];
const MAX_TERMINAL_COLUMNS: u64 = crate::runtime::MAX_COLS as u64;
const MAX_TERMINAL_ROWS: u64 = crate::runtime::MAX_ROWS as u64;
const MAX_WORKSPACES: usize = 500;
const MAX_TERMINALS: usize = 2_000;

#[derive(Clone)]
struct McpState {
    config: Arc<Config>,
    web_password_hash: Option<String>,
}

/// Build the authenticated, stateless MCP Streamable HTTP routes.
///
/// The returned router has no missing state and can be merged into the main
/// application router. Both spellings are intentional because some MCP client
/// URL normalizers retain a trailing slash.
pub fn router(config: Config) -> Router {
    router_with_password_hash(config, None)
}

pub(crate) fn router_with_password_hash(
    config: Config,
    web_password_hash: Option<String>,
) -> Router {
    crate::audit::initialize(&config);
    Router::new()
        .route("/mcp", post(mcp_post))
        .route("/mcp/", post(mcp_post))
        .layer(middleware::from_fn(response_headers))
        .with_state(McpState {
            config: Arc::new(config),
            web_password_hash,
        })
}

async fn response_headers(request: Request<Body>, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    response
        .headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn mcp_post(State(state): State<McpState>, request: Request<Body>) -> Response {
    let headers = request.headers();

    if !trusted_origin(headers) {
        return plain_error(StatusCode::FORBIDDEN, "untrusted Origin");
    }

    let bearer_configured = state.config.auth_token.is_some();
    let password_configured =
        state.config.web_password.is_some() || state.web_password_hash.is_some();
    if !bearer_configured && !password_configured {
        return plain_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MCP authentication is not configured",
        );
    }

    let bearer_ok = state
        .config
        .auth_token
        .as_deref()
        .is_some_and(|expected| authorized(headers, expected));
    let supplied_password = supplied_query_password(request.uri().query());
    let password_ok = supplied_password.is_some_and(|supplied| {
        state
            .config
            .web_password
            .as_deref()
            .is_some_and(|expected| passwords_equal(supplied, expected))
            || state
                .web_password_hash
                .as_deref()
                .is_some_and(|hash| verify_password_hash(supplied, hash))
    });
    if !bearer_ok && !password_ok {
        let mut response = plain_error(StatusCode::UNAUTHORIZED, "unauthorized");
        if bearer_configured {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"webterm-mcp\""),
            );
        }
        return response;
    }

    if !is_json_content_type(&headers) {
        return plain_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json",
        );
    }
    if !accepts_json(&headers) {
        return plain_error(
            StatusCode::NOT_ACCEPTABLE,
            "Accept must permit application/json",
        );
    }
    if let Some(version) = protocol_version_header(&headers) {
        match version {
            Ok(version) if SUPPORTED_PROTOCOL_VERSIONS.contains(&version) => {}
            Ok(_) | Err(()) => {
                return rpc_response(
                    StatusCode::BAD_REQUEST,
                    rpc_error(Value::Null, -32602, "Unsupported MCP-Protocol-Version"),
                );
            }
        }
    }

    let body = match to_bytes(request.into_body(), MAX_REQUEST_BYTES).await {
        Ok(body) => body,
        Err(_) => return plain_error(StatusCode::PAYLOAD_TOO_LARGE, "request body is too large"),
    };

    let request: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return rpc_response(
                StatusCode::BAD_REQUEST,
                rpc_error(Value::Null, -32700, "Parse error"),
            );
        }
    };

    let object = match valid_request(&request) {
        Ok(object) => object,
        Err(()) => {
            return rpc_response(
                StatusCode::BAD_REQUEST,
                rpc_error(Value::Null, -32600, "Invalid Request"),
            );
        }
    };
    let id = object.get("id").cloned();
    let method = object["method"].as_str().expect("validated method");

    // JSON-RPC notifications never have a protocol response. Streamable HTTP
    // acknowledges accepted notifications with an empty 202 response.
    if id.is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let id = id.unwrap_or(Value::Null);

    let params = match object.get("params") {
        None | Some(Value::Null) => None,
        Some(Value::Object(params)) => Some(params),
        Some(_) => {
            return rpc_response(
                StatusCode::OK,
                rpc_error(id, -32602, "Invalid params: expected an object"),
            );
        }
    };

    let audit_start = Instant::now();
    let audit_config = state.config.clone();
    let audit_id = if method == "tools/call" {
        let config = audit_config.clone();
        let owned = params.cloned();
        tokio::task::spawn_blocking(move || crate::audit::begin(&config, owned.as_ref()))
            .await
            .ok()
            .and_then(Result::ok)
    } else {
        None
    };
    let result = match method {
        "initialize" => initialize(params),
        "ping" => Ok(json!({})),
        "tools/list" => list_tools(params),
        "tools/call" => call_tool(state.config, params).await,
        _ => Err(RpcFailure::new(-32601, "Method not found")),
    };

    if let Some(audit_id) = audit_id {
        let (value, failed) = match &result {
            Ok(value) => (
                value.clone(),
                value
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
            Err(error) => (json!({"error":error.message}), true),
        };
        let duration = audit_start.elapsed().as_millis();
        let _ = tokio::task::spawn_blocking(move || {
            crate::audit::finish(&audit_config, audit_id, &value, failed, duration)
        })
        .await;
    }
    let message = match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => rpc_error(id, error.code, &error.message),
    };
    rpc_response(StatusCode::OK, message)
}

fn valid_request(value: &Value) -> std::result::Result<&Map<String, Value>, ()> {
    let object = value.as_object().ok_or(())?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || !object.get("method").is_some_and(Value::is_string)
    {
        return Err(());
    }
    if let Some(id) = object.get("id")
        && !id.is_null()
        && !id.is_string()
        && !id.is_number()
    {
        return Err(());
    }
    Ok(object)
}

fn initialize(params: Option<&Map<String, Value>>) -> RpcResult {
    let params = params.ok_or_else(|| RpcFailure::invalid_params("missing initialize params"))?;
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcFailure::invalid_params("protocolVersion must be a string"))?;
    if params
        .get("capabilities")
        .is_some_and(|value| !value.is_object())
    {
        return Err(RpcFailure::invalid_params("capabilities must be an object"));
    }
    if params
        .get("clientInfo")
        .is_some_and(|value| !value.is_object())
    {
        return Err(RpcFailure::invalid_params("clientInfo must be an object"));
    }
    let negotiated = SUPPORTED_PROTOCOL_VERSIONS
        .iter()
        .copied()
        .find(|version| *version == requested)
        .unwrap_or(LATEST_PROTOCOL_VERSION);
    Ok(json!({
        "protocolVersion": negotiated,
        "capabilities": {"tools":{"listChanged":false}},
        "serverInfo": {"name":"webterm","version":VERSION},
        "instructions":crate::webterm_cmd::INSTRUCTIONS
    }))
}

fn list_tools(params: Option<&Map<String, Value>>) -> RpcResult {
    if params
        .and_then(|params| params.get("cursor"))
        .is_some_and(|cursor| !cursor.is_null())
    {
        return Err(RpcFailure::invalid_params(
            "pagination cursors are not supported",
        ));
    }
    Ok(json!({"tools":tool_definitions()}))
}

async fn call_tool(config: Arc<Config>, params: Option<&Map<String, Value>>) -> RpcResult {
    let params = params.ok_or_else(|| RpcFailure::invalid_params("missing tools/call params"))?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| RpcFailure::invalid_params("tool name must be a non-empty string"))?;
    let computer_use = cfg!(target_os = "linux") && name == "computer_use";
    if name != "webterm"
        && !computer_use
        && !LEGACY_TOOL_NAMES.contains(&name)
        && !FILE_TOOL_NAMES.contains(&name)
    {
        return Err(RpcFailure::invalid_params(format!("unknown tool {name:?}")));
    }
    let arguments = match params.get("arguments") {
        None => Map::new(),
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(_) => {
            return Ok(tool_error("tool arguments must be an object"));
        }
    };
    static FILE_LIMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let media_slot = if name == "get_image" || FILE_TOOL_NAMES.contains(&name) {
        Some(
            FILE_LIMIT
                .acquire()
                .await
                .expect("file semaphore remains open"),
        )
    } else {
        None
    };
    static COMMAND_LIMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
    static FILTER_LIMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
    let limit = if name == "webterm" {
        match arguments.get("action").and_then(Value::as_str) {
            None | Some("bash" | "python") => Some(&COMMAND_LIMIT),
            Some("read") if arguments.contains_key("filter") => Some(&FILTER_LIMIT),
            _ => None,
        }
    } else {
        None
    };
    let shell_slot = if let Some(limit) = limit {
        match limit.try_acquire() {
            Ok(slot) => Some(slot),
            Err(_) => {
                return Ok(tool_error(
                    "Eight calls of this kind are active. Wait for one to finish or use wait_s=0 when starting long commands.",
                ));
            }
        }
    } else {
        None
    };
    static DESKTOP_LIMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let desktop_slot = if computer_use {
        match DESKTOP_LIMIT.try_acquire() {
            Ok(slot) => Some(slot),
            Err(_) => {
                return Ok(tool_error(
                    "A computer_use call is active. Wait for its screenshot before sending another action.",
                ));
            }
        }
    } else {
        None
    };
    let name = name.to_owned();
    let task = tokio::task::spawn_blocking(move || {
        let _shell_slot = shell_slot;
        let _media_slot = media_slot;
        let _desktop_slot = desktop_slot;
        #[cfg(target_os = "linux")]
        if name == "computer_use" {
            validate_optional_tracking(&arguments)?;
            let mut arguments = arguments;
            let display = optional_string(&arguments, "display")?
                .map(str::to_owned)
                .or_else(crate::desktop::default_display)
                .unwrap_or_else(|| ":0".to_owned());
            arguments.remove("display");
            arguments.remove("task");
            arguments.remove("summary");
            return crate::computer_use::execute(&display, Value::Object(arguments));
        }
        if name == "get_image" {
            reject_unknown(
                &arguments,
                &["workspace_id", "path", "jpeg", "task", "summary"],
            )?;
            let jpeg = match arguments.get("jpeg") {
                None => true,
                Some(Value::Bool(value)) => *value,
                Some(_) => bail!("jpeg must be a boolean"),
            };
            validate_tracking(
                arguments.get("task").context("task is required")?,
                arguments.get("summary").context("summary is required")?,
            )?;
            crate::image_tool::read(
                &config,
                required_string(&arguments, "workspace_id")?,
                required_string(&arguments, "path")?,
                jpeg,
            )
        } else if FILE_TOOL_NAMES.contains(&name.as_str()) {
            reject_unknown(&arguments, &["workspace_id", "paths", "task", "summary"])?;
            validate_optional_tracking(&arguments)?;
            crate::mcp_files::read(
                &config,
                required_string(&arguments, "workspace_id")?,
                arguments.get("paths").context("paths is required")?,
                name == "get_audios",
            )
        } else if name == "webterm" && arguments.contains_key("action") {
            execute_action(&config, &arguments).map(tool_success)
        } else if name == "webterm" {
            reject_unknown(&arguments, &["cmd", "text", "workspace", "task", "summary"])?;
            let max_chars = if !arguments.contains_key("text") {
                crate::webterm_cmd::parse_for_tracking(required_string(&arguments, "cmd")?)
                    .ok()
                    .filter(|cmd| cmd.op == "read")
                    .map_or(crate::output_preview::DEFAULT_CHARS, |cmd| cmd.max_chars)
            } else {
                crate::output_preview::DEFAULT_CHARS
            };
            crate::shell_tool::execute_with_metadata(
                &config,
                required_string(&arguments, "cmd")?,
                optional_string(&arguments, "text")?,
                optional_string(&arguments, "workspace")?,
                optional_string(&arguments, "task")?,
                optional_string(&arguments, "summary")?,
            )
            .map(|result| compact_tool_success(result, max_chars))
        } else {
            execute_tool(&config, &name, &arguments).map(tool_success)
        }
    })
    .await;
    let result = match task {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => tool_error(&format!("{error:#}")),
        Err(error) => {
            tracing::error!(error = %error, "MCP tool task failed");
            tool_error("tool execution failed")
        }
    };
    Ok(result)
}

fn validate_optional_tracking(args: &Map<String, Value>) -> Result<()> {
    if args.contains_key("task") || args.contains_key("summary") {
        validate_tracking(
            args.get("task").context("task is required with summary")?,
            args.get("summary")
                .context("summary is required with task")?,
        )?;
    }
    Ok(())
}

fn execute_action(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let action = required_string(args, "action")?;
    let mut allowed = vec!["action", "workspace", "task", "summary"];
    allowed.extend_from_slice(match action {
        "bash" | "python" => &["cmd", "wait_s"],
        "type" => &["terminal_id", "text", "keys"],
        "read" => &["terminal_id", "filter"],
        "destroy" => &["terminal_id"],
        _ => bail!("action must be bash, python, read, type or destroy"),
    });
    reject_unknown(args, &allowed)?;
    validate_optional_tracking(args)?;
    let workspace = optional_string(args, "workspace")?;
    let mut result = if matches!(action, "bash" | "python") {
        let workspace = workspace.context("workspace is required for bash and python")?;
        if !workspace.starts_with('/') || workspace.len() > 4096 || workspace.contains('\0') {
            bail!("workspace must be an absolute folder path");
        }
        let source = required_string(args, "cmd")?;
        if source.contains('\0') {
            bail!("cmd cannot contain NUL bytes");
        }
        let mut command = json!({"workspace_id":workspace,"full_output":true});
        command[if action == "bash" { "command" } else { "code" }] = json!(source);
        if let Some(wait) = args.get("wait_s") {
            command["wait_s"] = wait.clone();
        }
        let raw = tool_command(config, action, command.as_object().unwrap())?;
        let mut result = crate::output_preview::compact(raw, crate::output_preview::DEFAULT_CHARS);
        result.as_object_mut().unwrap().retain(|key, _| {
            matches!(
                key.as_str(),
                "workspace_id"
                    | "terminal_id"
                    | "running"
                    | "exit_code"
                    | "text"
                    | "chars"
                    | "omitted"
                    | "read_more"
                    | "retention_limited"
            )
        });
        if result.get("read_more").is_some() {
            result["read_more"] =
                json!("Use action=read with terminal_id and a filter to search retained output.");
        }
        result
    } else {
        let id = required_positive_i64(args, "terminal_id")?;
        let database = Database::open_config(config)?;
        let terminal = database.terminal_by_id(id)?;
        let path = database.workspace_by_id(terminal.workspace_id)?.path;
        let path = canonical_workspace_path(config, &path)?;
        if let Some(workspace) = workspace {
            let requested = Path::new(workspace);
            if !requested.is_absolute() || canonical_workspace_path(config, requested)? != path {
                bail!("terminal does not belong to workspace");
            }
        }
        match action {
            "read" => read_action(config, &terminal, &path, optional_string(args, "filter")?)?,
            "type" => {
                let mut input = optional_string(args, "text")?
                    .unwrap_or_default()
                    .to_owned();
                if let Some(keys) = args.get("keys") {
                    crate::terminal_keys::append(&mut input, keys)?;
                }
                if input.is_empty() || input.len() > MAX_WRITE_BYTES {
                    bail!("type requires 1 to {MAX_WRITE_BYTES} bytes of text, keys, or both");
                }
                write_terminal(config, &terminal, &input, false)?;
                json!({"terminal_id":id,"workspace_id":terminal.workspace_id,"bytes_written":input.len()})
            }
            "destroy" => {
                TerminalManager::new(config)?.stop(terminal.session_id())?;
                database.set_terminal_status(id, "stopped")?;
                match fs::remove_dir_all(command_folder(config, &terminal)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error).context("remove retained terminal output"),
                }
                database.delete_terminal(id)?;
                json!({"terminal_id":id,"workspace_id":path,"status":"destroyed"})
            }
            _ => unreachable!("validated terminal action"),
        }
    };
    public_paths(config, &mut result)?;
    Ok(result)
}

fn read_action(
    config: &Config,
    terminal: &Terminal,
    cwd: &Path,
    filter: Option<&str>,
) -> Result<Value> {
    if let Some(filter) = filter
        && (filter.trim().is_empty() || filter.len() > 4096 || filter.contains('\0'))
    {
        bail!("filter must be nonempty Bash text of at most 4096 UTF-8 bytes");
    }
    let manager = TerminalManager::new(config)?;
    let (source, running, exit_code, input_limited) = if let Some(record) =
        command_result(config, terminal, true)?
    {
        (
            record["output"].as_str().unwrap_or_default().to_owned(),
            record["running"].as_bool().unwrap_or(false),
            record["exit_code"].clone(),
            record["retention_limited"] == true,
        )
    } else {
        let source = manager.capture(terminal.session_id(), crate::runtime::MAX_CAPTURE_LINES)?;
        let limited = source.lines().count() >= usize::from(crate::runtime::MAX_CAPTURE_LINES)
            || source.len() >= crate::runtime::MAX_SNAPSHOT.saturating_sub(3);
        (
            source,
            manager.has_session(terminal.session_id())?,
            Value::Null,
            limited,
        )
    };
    let mut result = json!({
        "workspace_id":cwd, "terminal_id":terminal.id, "running":running, "exit_code":exit_code,
        "retention_limited":input_limited
    });
    let mut output_limited = false;
    let output = if let Some(filter) = filter {
        let filtered = crate::terminal_filter::apply(filter, &source, cwd)?;
        for key in [
            "filter_exit_code",
            "filter_stderr",
            "filter_stderr_truncated",
            "filter_timed_out",
            "filter_output_limit_hit",
        ] {
            if let Some(value) = filtered.get(key) {
                result[key] = value.clone();
            }
        }
        output_limited = filtered["retention_limited"] == true;
        filtered["output"].as_str().unwrap_or_default().to_owned()
    } else {
        source
    };
    let (text, truncated) = latest_words(&output);
    result["text"] = json!(text);
    result["truncated"] = json!(truncated || output_limited);
    Ok(result)
}

fn latest_words(text: &str) -> (&str, bool) {
    let mut words = text.split_whitespace().rev();
    let word_start = words
        .nth(READ_WORDS - 1)
        .map(|word| word.as_ptr() as usize - text.as_ptr() as usize);
    let mut start = if words.next().is_some() {
        word_start.unwrap_or(0)
    } else {
        0
    };
    start = start.max(text.len().saturating_sub(MAX_READ_BYTES));
    while !text.is_char_boundary(start) {
        start += 1;
    }
    (&text[start..], start != 0)
}

/// Shared entry point for the compact MCP command and flat CLI aliases.
pub fn execute_cmd(config: &Config, text: &str) -> Result<Value> {
    let mut cmd = crate::webterm_cmd::parse(text)?;
    crate::call_context::CallContext::from_env(config)?.apply(config, &mut cmd)?;
    if !cmd.args.contains_key("workspace_id") {
        if let Some(id) = cmd.args.get("terminal_id").and_then(Value::as_i64) {
            let db = Database::open_config(config)?;
            let terminal = db.terminal_by_id(id)?;
            let workspace = db.workspace_by_id(terminal.workspace_id)?;
            let canonical = canonical_workspace_path(config, &workspace.path)?;
            cmd.args.insert("workspace_id".into(), json!(canonical));
        }
    }
    if matches!(cmd.op.as_str(), "run" | "python") && !cmd.args.contains_key("workspace_id") {
        bail!("run/python requires the workspace parameter (or a legacy WORKSPACE path in cmd)");
    }
    if let (Some(task), Some(summary)) = (&cmd.task, &cmd.summary) {
        validate_tracking(&json!(task), &json!(summary))?;
    }
    if cmd.op == "help" {
        return crate::webterm_cmd::help(cmd.args.get("topic").and_then(Value::as_str));
    }
    if cmd.op == "ls" {
        return compact_list(config, &cmd);
    }
    let name = match cmd.op.as_str() {
        "new" => "terminal_create",
        "read" => "terminal_read",
        "write" => "terminal_write",
        "run" => "bash",
        "python" => "python",
        "resize" => "terminal_resize",
        "stop" => "terminal_stop",
        "ensure" => "workspace_ensure",
        "status" => "status",
        _ => bail!("unknown command; use help"),
    };
    let mut args = cmd.args.clone();
    if matches!(name, "bash" | "python" | "terminal_read" | "terminal_write") {
        args.insert(
            "task".into(),
            json!(cmd.task.as_deref().unwrap_or("Untracked command")),
        );
        args.insert(
            "summary".into(),
            json!(cmd.summary.clone().unwrap_or_else(|| {
                "0/100 Quality score not supplied; include task and summary".to_owned()
            })),
        );
    }
    let mut raw = execute_tool(config, name, &args)?;
    if matches!(cmd.op.as_str(), "read" | "run" | "python") {
        let mut result = crate::webterm_cmd::compact_output(&raw, &cmd);
        if cmd.op == "read" && cmd.wait > 0.0 && raw["running"] == true {
            let baseline = cmd
                .if_changed
                .clone()
                .unwrap_or_else(|| result["snapshot"].as_str().unwrap().to_owned());
            let start = Instant::now();
            while result["snapshot"] == baseline
                && raw["running"] == true
                && start.elapsed().as_secs_f64() < cmd.wait
            {
                std::thread::sleep(
                    Duration::from_millis(100)
                        .min(Duration::from_secs_f64(cmd.wait).saturating_sub(start.elapsed())),
                );
                raw = execute_tool(config, name, &args)?;
                result = crate::webterm_cmd::compact_output(&raw, &cmd);
            }
        }
        return Ok(result);
    }
    if let Some(terminal) = raw.get("terminal") {
        return Ok(compact_terminal(terminal));
    }
    if let Some(workspace) = raw.get("workspace") {
        return Ok(json!({"workspace_id":workspace["path"]}));
    }
    Ok(raw)
}

fn compact_terminal(terminal: &Value) -> Value {
    json!({"workspace_id":terminal["workspace_id"],"terminal_id":terminal["id"],"name":terminal["name"],"status":terminal["status"]})
}

fn compact_list(config: &Config, cmd: &crate::webterm_cmd::Parsed) -> Result<Value> {
    let database = Database::open_config(config)?;
    let manager = TerminalManager::new(config)?;
    if cmd.args.get("kind").and_then(Value::as_str) == Some("terminals")
        && !cmd.args.contains_key("workspace_id")
    {
        let records = database.list_terminals(None)?;
        let paths = database
            .list_workspaces()?
            .into_iter()
            .filter_map(|w| {
                canonical_workspace_path(config, &w.path)
                    .ok()
                    .map(|p| (w.id, p))
            })
            .collect::<HashMap<_, _>>();
        let visible = records
            .iter()
            .filter(|t| paths.contains_key(&t.workspace_id))
            .collect::<Vec<_>>();
        let page = visible
            .iter()
            .skip(cmd.offset)
            .take(cmd.limit)
            .collect::<Vec<_>>();
        let live = manager
            .live_sessions(page.iter().map(|t| t.session_id()))
            .unwrap_or_default();
        let selected = page.iter().map(|t|json!({"terminal_id":t.id,"workspace_id":paths[&t.workspace_id],"name":t.name,"status":if live.get(t.session_id()).copied().unwrap_or(false){"running"}else{"stopped"}})).collect::<Vec<_>>();
        let next = cmd.offset + selected.len();
        let mut value = json!({"terminals":selected,"total":visible.len()});
        if next < visible.len() {
            value["next_offset"] = json!(next);
        }
        return Ok(value);
    }
    if cmd.args.contains_key("workspace_id") {
        let workspace = workspace_arg(config, &cmd.args, false)?.context("workspace required")?;
        let terminals = database.list_terminals(Some(workspace.id))?;
        let total = terminals.len();
        let live = manager
            .live_sessions(
                terminals
                    .iter()
                    .skip(cmd.offset)
                    .take(cmd.limit)
                    .map(|t| t.session_id()),
            )
            .unwrap_or_default();
        let selected = terminals.iter().skip(cmd.offset).take(cmd.limit).map(|t| {
            let alive = live.get(t.session_id()).copied().unwrap_or(false);
            json!({"terminal_id":t.id,"name":t.name,"status":if alive {"running"} else {"stopped"}})
        }).collect::<Vec<_>>();
        let next = cmd.offset + selected.len();
        let mut out = json!({"workspace_id":workspace.path,"terminals":selected,"total":total});
        if next < total {
            out["next_offset"] = json!(next);
        }
        return Ok(out);
    }
    let workspaces = database.list_workspaces()?;
    let total = workspaces.len();
    let selected = workspaces
        .iter()
        .skip(cmd.offset)
        .take(cmd.limit)
        .map(|w| json!({"workspace_id":w.path,"name":w.name}))
        .collect::<Vec<_>>();
    let next = cmd.offset + selected.len();
    let mut out = json!({"workspaces":selected,"total":total});
    if next < total {
        out["next_offset"] = json!(next);
    }
    Ok(out)
}

fn compact_tool_success(result: Value, max_chars: usize) -> Value {
    let result = crate::output_preview::compact(result, max_chars);
    json!({"content":[],"structuredContent":result,"isError":false})
}

fn tool_definitions() -> Vec<Value> {
    vec![
        tool_definition(
            "webterm",
            "WebTerm",
            crate::webterm_cmd::DESCRIPTION,
            object_schema(
                json!({
                    "action":{"type":"string","enum":["bash","python","read","type","destroy"]},
                    "cmd":{"type":"string","minLength":1,"maxLength":32768,"description":"Literal Bash source for bash or Python source for python. Required for those actions. Up to 32 KiB in UTF-8."},
                    "workspace":{"type":"string","minLength":1,"maxLength":4096,"pattern":"^/","description":"Absolute workspace folder. Required for bash and python. Optional workspace check for other actions."},
                    "terminal_id":{"type":"integer","minimum":1,"description":"ID returned by bash or python. Required for read, type and destroy."},
                    "filter":{"type":"string","minLength":1,"maxLength":4096,"description":"For read. Bash command or pipeline, e.g. grep -nF 'needle'. It receives all retained terminal text on stdin before the response is limited."},
                    "text":{"type":"string","maxLength":65536,"description":"For type. Literal input. To submit a line, include Enter in keys."},
                    "keys":{"anyOf":[{"type":"string","minLength":1,"maxLength":64},{"type":"array","minItems":1,"maxItems":crate::terminal_keys::MAX_KEYS,"items":{"type":"string","minLength":1,"maxLength":64}}],"description":"For type. A key chord or ordered list of chords, sent after text. Examples: Enter, Ctrl+C, Alt+B, Shift+Tab, Ctrl+Shift+Left."},
                    "wait_s":{"type":"number","minimum":0,"maximum":20,"description":"For bash and python. Seconds to wait for completion (default 20). Use 0 to get a terminal ID immediately."},
                    "task":{"type":"string","minLength":1,"maxLength":80,"description":"Optional descriptive name to reuse across related calls. Supply with summary."},
                    "summary":{"type":"string","minLength":7,"maxLength":2048,"description":"Optional one-line status of fewer than 50 words, starting with an honest quality score such as 75/100. Supply with task."}
                }),
                &["action"],
            ),
            json!({"type":"object","properties":{"text":{"type":"string","description":"Command preview or the latest 1,000 words from read, capped at 8 KiB after filtering."},"terminal_id":{"type":"integer"},"workspace_id":{"type":"string"},"running":{"type":"boolean"},"exit_code":{"type":["integer","null"]}}}),
            json!({"readOnlyHint":false,"destructiveHint":true,"idempotentHint":false,"openWorldHint":true}),
        ),
        tool_definition(
            "get_image",
            "Get image",
            "Return a workspace PNG/JPEG/GIF/WebP as native image content, not base64 text. Returns JPEG quality 90 at the original resolution by default; prefer it and use jpeg=false only when exact original bytes are needed. Max 16 MiB, 32 megapixels.",
            object_schema(
                json!({"workspace_id":{"type":"string","minLength":1,"maxLength":4096},"path":{"type":"string","minLength":1,"maxLength":4096},"jpeg":{"type":"boolean","default":true,"description":"Default true: JPEG quality 90 at original resolution (preferred). false returns the original file bytes."},"task":{"type":"string","minLength":1,"maxLength":80},"summary":{"type":"string","minLength":7,"maxLength":2048}}),
                &["workspace_id", "path", "task", "summary"],
            ),
            crate::output_contracts::schema("get_image"),
            json!({"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false}),
        ),
        file_tool_definition(
            "get_textfiles",
            "Get text files",
            "Return UTF-8 workspace files as text content blocks in path order. Up to 16 paths and 256 KiB total. Structured file metadata follows the same order.",
        ),
        file_tool_definition(
            "get_audios",
            "Get audio files",
            "Return workspace WAV, MP3, Ogg, FLAC, M4A or AAC files as native MCP audio content blocks in path order. Up to 16 paths and 16 MiB total. Structured file metadata follows the same order.",
        ),
        #[cfg(target_os = "linux")]
        computer_use_definition(),
    ]
}

#[cfg(target_os = "linux")]
fn computer_use_definition() -> Value {
    use crate::computer_use::{
        DEFAULT_SETTLE_MS, DISPLAY_PATTERN, MAX_ACTIONS, MAX_CHORDS, MAX_CLICK_POINTS, MAX_POINTS,
        MAX_SETTLE_MS, MAX_TEXT,
    };
    let coordinate = json!({"type":"integer","minimum":0,"maximum":32767});
    let point = object_schema(
        json!({"x":coordinate.clone(),"y":coordinate.clone()}),
        &["x", "y"],
    );
    let button = json!({"type":"string","enum":["left","middle","right"],"default":"left"});
    let chord = json!({"type":"string","minLength":1,"maxLength":64});
    let mut properties = json!({
        "action":{"type":"string","enum":["move","click","scroll","drag","type"]},
        "x":coordinate.clone(),
        "y":coordinate.clone(),
        "button":button,
        "count":{"type":"integer","minimum":1,"maximum":3,"default":1,"description":"Click count."},
        "direction":{"type":"string","enum":["up","down","left","right"],"description":"Scroll direction. With no x and y, scroll at the current pointer."},
        "ticks":{"type":"integer","minimum":1,"maximum":30,"default":3,"description":"Scroll wheel ticks."},
        "points":{"type":"array","minItems":2,"maxItems":MAX_CLICK_POINTS,"items":point.clone(),
            "description":"For click. Click these known targets in order. Omit x, y and count. Use separate calls if a later target depends on an intermediate image."},
        "path":{"type":"array","minItems":2,"maxItems":MAX_POINTS,"items":point,
            "description":"Drag waypoints in order. Three or more points can form a smooth curve."},
        "duration_ms":{"type":"integer","minimum":50,"maximum":3000,"default":500,"description":"Drag duration."},
        "text":{"type":"string","maxLength":MAX_TEXT,"description":"For type. Literal text entered before keys, using the display's base and Shift keymap."},
        "keys":{"anyOf":[chord.clone(),{"type":"array","minItems":1,"maxItems":MAX_CHORDS,"items":chord}],
            "description":"For type. A key chord or ordered list, e.g. Ctrl+L, Ctrl+Shift+Tab, Meta+D, Return, or Escape. Meta maps to Super."}
    });
    let batch_item = object_schema(properties.clone(), &["action"]);
    properties["action"]["enum"] = json!(["screenshot", "move", "click", "scroll", "drag", "type"]);
    properties["actions"] = json!({
        "type":"array","minItems":1,"maxItems":MAX_ACTIONS,"items":batch_item,
        "description":"Run known inputs in order and return a single JPEG. Omit the top-level action and its fields. Use separate calls for inputs that depend on an intermediate image."
    });
    properties["display"] = json!({
        "type":"string","pattern":DISPLAY_PATTERN,
        "description":"Local X11 display, e.g. :1 or :1.0. Defaults to :0, or the lowest-numbered available display."
    });
    properties["settle_ms"] = json!({
        "type":"integer","minimum":0,"maximum":MAX_SETTLE_MS,
        "description":format!("Delay before capture. Defaults to {DEFAULT_SETTLE_MS} ms after the last input and 0 ms for screenshot-only calls.")
    });
    properties["task"] = json!({"type":"string","minLength":1,"maxLength":80});
    properties["summary"] = json!({"type":"string","minLength":7,"maxLength":2048});
    let mut schema = object_schema(properties, &[]);
    schema["oneOf"] = json!([
        {"required":["action"],"not":{"required":["actions"]}},
        {"required":["actions"],"propertyNames":{"enum":["actions","display","settle_ms","task","summary"]}}
    ]);
    tool_definition(
        "computer_use",
        "Computer use",
        "Control a local Linux X11 desktop with one action or an ordered batch of inputs. Each successful call returns one full-screen native JPEG. Use it as the next view of the desktop. Call screenshot for the initial view or when the previous image is stale or missing. Coordinates are pixels from the screenshot's top left.",
        schema,
        object_schema(
            json!({"display":{"type":"string"},"width":{"type":"integer"},"height":{"type":"integer"},"bytes":{"type":"integer"}}),
            &["display", "width", "height", "bytes"],
        ),
        json!({"readOnlyHint":false,"destructiveHint":true,"idempotentHint":false,"openWorldHint":true}),
    )
}

fn file_tool_definition(name: &str, title: &str, description: &str) -> Value {
    tool_definition(
        name,
        title,
        description,
        object_schema(
            json!({
                "workspace_id":{"type":"string","minLength":1,"maxLength":4096,"pattern":"^/","description":"Absolute workspace folder."},
                "paths":{"type":"array","minItems":1,"maxItems":crate::mcp_files::MAX_PATHS,"items":{"type":"string","minLength":1,"maxLength":4096},"description":"File paths relative to the workspace."},
                "task":{"type":"string","minLength":1,"maxLength":80},
                "summary":{"type":"string","minLength":7,"maxLength":2048}
            }),
            &["workspace_id", "paths"],
        ),
        object_schema(
            json!({
                "workspace_id":{"type":"string"},
                "files":{"type":"array","items":object_schema(
                    json!({"path":{"type":"string"},"bytes":{"type":"integer"},"mime_type":{"type":"string"}}),
                    &["path","bytes","mime_type"]
                )}
            }),
            &["workspace_id", "files"],
        ),
        json!({"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false}),
    )
}

fn execute_tool(config: &Config, name: &str, arguments: &Map<String, Value>) -> Result<Value> {
    let mut operational = arguments.clone();
    let tracked = matches!(
        name,
        "bash" | "python" | "terminal_write" | "terminal_read" | "terminal_capture"
    );
    if tracked || operational.contains_key("task") || operational.contains_key("summary") {
        let task = operational.remove("task").context("task is required")?;
        let summary = operational
            .remove("summary")
            .context("summary is required")?;
        validate_tracking(&task, &summary)?;
    }
    let arguments = &operational;
    if name.starts_with("terminal_") || matches!(name, "bash" | "python" | "workspace_ensure") {
        let path = arguments
            .get("workspace_id")
            .and_then(Value::as_str)
            .context(
                "workspace_id must be an absolute folder path; numeric IDs are not accepted",
            )?;
        if !path.starts_with('/') || path.contains('\0') || path.len() > 4096 {
            bail!("workspace_id must be an absolute folder path");
        }
    }
    let mut result = match name {
        "workspace_ensure" => tool_workspace_ensure(config, arguments),
        "bash" | "python" => tool_command(config, name, arguments),
        "terminal_read" => tool_terminal_capture(config, arguments),
        "status" => tool_status(config, arguments),
        "workspace_list" => tool_workspace_list(config, arguments),
        "terminal_list" => tool_terminal_list(config, arguments),
        "terminal_create" => tool_terminal_create(config, arguments),
        "terminal_capture" => tool_terminal_capture(config, arguments),
        "terminal_write" => tool_terminal_write(config, arguments),
        "terminal_resize" => tool_terminal_resize(config, arguments),
        "terminal_stop" => tool_terminal_stop(config, arguments),
        _ => bail!("unknown tool"),
    }?;
    public_paths(config, &mut result)?;
    Ok(result)
}

fn tool_status(config: &Config, arguments: &Map<String, Value>) -> Result<Value> {
    reject_unknown(arguments, &[])?;
    let manager = TerminalManager::new(config)?;
    let db = Database::open_config(config)?;
    let runtime_ready = std::os::unix::net::UnixStream::connect(&config.runtime_socket).is_ok();
    let running = if runtime_ready {
        let terminals = db.list_terminals(None)?;
        manager
            .live_sessions(terminals.iter().map(|t| t.session_id()))
            .map(|live| live.values().filter(|alive| **alive).count())
            .unwrap_or(0)
    } else {
        0
    };
    Ok(
        json!({"service":"webterm","running":true,"runtime_ready":runtime_ready,
              "workspaces":db.list_workspaces()?.len(),"running_terminals":running}),
    )
}

fn tool_workspace_list(config: &Config, arguments: &Map<String, Value>) -> Result<Value> {
    reject_unknown(arguments, &[])?;
    let manager = TerminalManager::new(config)?;
    let database = Database::open_config(config)?;
    let mut workspaces = database.list_workspaces()?;
    let mut terminals = database.list_terminals(None)?;
    let truncated = workspaces.len() > MAX_WORKSPACES || terminals.len() > MAX_TERMINALS;
    workspaces.truncate(MAX_WORKSPACES);
    terminals.truncate(MAX_TERMINALS);

    let mut by_workspace: HashMap<i64, Vec<Value>> = HashMap::new();
    for terminal in terminals {
        by_workspace
            .entry(terminal.workspace_id)
            .or_default()
            .push(terminal_json(&terminal, Some(&manager)));
    }
    let workspaces = workspaces
        .into_iter()
        .map(|workspace| {
            let terminals = by_workspace.remove(&workspace.id).unwrap_or_default();
            json!({
                "id":workspace.id,
                "name":workspace.name,
                "path":workspace.path,
                "created_at":workspace.created_at,
                "updated_at":workspace.updated_at,
                "terminals":terminals
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({"workspaces":workspaces,"truncated":truncated}))
}

fn tool_terminal_list(config: &Config, arguments: &Map<String, Value>) -> Result<Value> {
    reject_unknown(arguments, &["workspace_id"])?;
    let workspace_id = workspace_arg(config, arguments, false)?.map(|w| w.id);
    let database = Database::open_config(config)?;
    let manager = TerminalManager::new(config)?;
    if let Some(workspace_id) = workspace_id {
        database.workspace_by_id(workspace_id)?;
    }
    let mut terminals = database.list_terminals(workspace_id)?;
    let truncated = terminals.len() > MAX_TERMINALS;
    terminals.truncate(MAX_TERMINALS);
    Ok(json!({
        "workspace_id":workspace_id,
        "terminals":terminals.iter().map(|terminal| terminal_json(terminal, Some(&manager))).collect::<Vec<_>>(),
        "truncated":truncated
    }))
}

fn tool_terminal_create(config: &Config, arguments: &Map<String, Value>) -> Result<Value> {
    reject_unknown(arguments, &["workspace_id", "name", "cols", "rows"])?;
    let name = optional_string(arguments, "name")?;
    if let Some(name) = name {
        validate_terminal_name(name)?;
    }
    let columns = bounded_u16(arguments, "cols", 80, 2, MAX_TERMINAL_COLUMNS)?;
    let rows = bounded_u16(arguments, "rows", 24, 2, MAX_TERMINAL_ROWS)?;

    // All arguments are validated before the database reservation or native
    // process creation. The reservation is deleted on every startup failure.
    let mut database = Database::open_config(config)?;
    let workspace = workspace_arg(config, arguments, true)?.context("workspace_id is required")?;
    let workspace_id = workspace.id;
    let manager = TerminalManager::new(config).context("prepare terminal manager")?;
    let terminal = match name {
        Some(name) => database.reserve_terminal(workspace_id, name)?,
        None => database.reserve_default_terminal(workspace_id)?,
    };
    if let Err(error) = manager.create(terminal.session_id(), &workspace.path) {
        let _ = database.delete_terminal(terminal.id);
        return Err(error).context("start terminal");
    }
    if let Err(error) = manager.resize(terminal.session_id(), columns, rows) {
        let _ = manager.stop(terminal.session_id());
        let _ = database.delete_terminal(terminal.id);
        return Err(error).context("resize new terminal");
    }
    let terminal = match database.set_terminal_status(terminal.id, "running") {
        Ok(terminal) => terminal,
        Err(error) => {
            let _ = manager.stop(terminal.session_id());
            let _ = database.delete_terminal(terminal.id);
            return Err(error).context("persist running terminal status");
        }
    };
    Ok(json!({"terminal":terminal_json(&terminal, Some(&manager))}))
}

fn tool_terminal_capture(config: &Config, arguments: &Map<String, Value>) -> Result<Value> {
    reject_unknown(
        arguments,
        &[
            "workspace_id",
            "terminal_id",
            "lines",
            "full_output",
            "filter_cmd",
        ],
    )?;
    let terminal_id = required_positive_i64(arguments, "terminal_id")?;
    let filter = optional_string(arguments, "filter_cmd")?;
    if let Some(cmd) = filter {
        if cmd.trim().is_empty() || cmd.len() > 4096 || cmd.contains('\0') {
            bail!("filter_cmd must be nonempty Bash text of at most 4096 UTF-8 bytes");
        }
    }
    let lines = bounded_u16(
        arguments,
        "lines",
        if filter.is_some() { 1000 } else { 100 },
        1,
        MAX_CAPTURE_LINES,
    )?;
    let full = optional_bool(arguments, "full_output", false)?;
    let database = Database::open_config(config)?;
    let terminal = scoped_terminal(config, arguments, &database, terminal_id)?;
    let manager = TerminalManager::new(config)?;
    let mut result = if let Some(value) = command_result(config, &terminal, true)? {
        value
    } else {
        let output = manager.capture(terminal.session_id(), lines)?;
        let (output, capped) = truncate_utf8(output, MAX_CAPTURE_BYTES);
        json!({"terminal_id":terminal_id,"workspace_id":terminal.workspace_id,"running":manager.has_session(terminal.session_id())?,
               "exit_code":null,"output":output,"capture_limited":capped,"capture_lines":lines})
    };
    if let Some(cmd) = filter {
        let text = result["output"].as_str().unwrap_or("");
        let input_limited = result.get("retention_limited") == Some(&json!(true))
            || result.get("capture_limited") == Some(&json!(true));
        let cwd = database.workspace_by_id(terminal.workspace_id)?.path;
        let filtered = crate::terminal_filter::apply(cmd, text, &cwd)?;
        result["retention_limited"] = json!(false);
        for (key, value) in filtered.as_object().context("filter object")? {
            result[key] = value.clone();
        }
        result["filter_input_limited"] = json!(input_limited);
    }
    limit_output(&mut result, full);
    // Execution timestamps/PIDs and repeated warnings belong in diagnostics, not every poll.
    let keep = [
        "terminal_id",
        "workspace_id",
        "running",
        "exit_code",
        "output",
        "output_chars",
        "output_truncated",
        "omitted_chars",
        "full_output",
        "interrupted",
        "retention_limited",
        "capture_limited",
        "capture_lines",
        "filter_exit_code",
        "filter_stderr",
        "stderr",
        "stderr_chars",
        "stderr_retention_limited",
        "filter_input_chars",
        "filter_input_limited",
        "filter_stderr_truncated",
        "filter_timed_out",
        "filter_output_limit_hit",
    ];
    result
        .as_object_mut()
        .context("terminal result")?
        .retain(|key, _| keep.contains(&key.as_str()));
    Ok(result)
}

fn tool_terminal_write(config: &Config, arguments: &Map<String, Value>) -> Result<Value> {
    reject_unknown(arguments, &["workspace_id", "terminal_id", "data", "enter"])?;
    let terminal_id = required_positive_i64(arguments, "terminal_id")?;
    let data = required_string(arguments, "data")?;
    if data.len() > MAX_WRITE_BYTES {
        bail!("data must be at most {MAX_WRITE_BYTES} UTF-8 bytes")
    }
    let enter = optional_bool(arguments, "enter", false)?;
    let database = Database::open_config(config)?;
    let terminal = scoped_terminal(config, arguments, &database, terminal_id)?;
    write_terminal(config, &terminal, data, enter)?;
    Ok(json!({
        "terminal_id":terminal_id,
        "workspace_id":terminal.workspace_id,
        "bytes_written":data.len(),
        "enter":enter
    }))
}

fn write_terminal(config: &Config, terminal: &Terminal, data: &str, enter: bool) -> Result<()> {
    // Input to a running command preserves its collector; a new shell command
    // after completion switches captures back to the visible terminal screen.
    let record = command_folder(config, terminal).join("result.json");
    if record.is_file() {
        if let Ok(value) = serde_json::from_slice::<Value>(&fs::read(&record)?) {
            if value["running"] == false {
                match fs::rename(&record, record.with_file_name("previous.json")) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error).context("archive previous terminal output"),
                }
            }
        }
    }
    TerminalManager::new(config)?.write(terminal.session_id(), data, enter)
}

fn tool_terminal_resize(config: &Config, arguments: &Map<String, Value>) -> Result<Value> {
    reject_unknown(arguments, &["workspace_id", "terminal_id", "cols", "rows"])?;
    let terminal_id = required_positive_i64(arguments, "terminal_id")?;
    let columns = bounded_u16(arguments, "cols", 0, 2, MAX_TERMINAL_COLUMNS)?;
    let rows = bounded_u16(arguments, "rows", 0, 2, MAX_TERMINAL_ROWS)?;
    let database = Database::open_config(config)?;
    let terminal = scoped_terminal(config, arguments, &database, terminal_id)?;
    TerminalManager::new(config)?.resize(terminal.session_id(), columns, rows)?;
    Ok(
        json!({"terminal_id":terminal_id,"workspace_id":terminal.workspace_id,"cols":columns,"rows":rows}),
    )
}

fn tool_terminal_stop(config: &Config, arguments: &Map<String, Value>) -> Result<Value> {
    reject_unknown(arguments, &["workspace_id", "terminal_id"])?;
    let terminal_id = required_positive_i64(arguments, "terminal_id")?;
    let database = Database::open_config(config)?;
    let terminal = scoped_terminal(config, arguments, &database, terminal_id)?;
    let manager = TerminalManager::new(config)?;
    manager.stop(terminal.session_id())?;
    let terminal = database.set_terminal_status(terminal_id, "stopped")?;
    Ok(json!({"terminal":terminal_json(&terminal, Some(&manager))}))
}

fn workspace_arg(
    config: &Config,
    arguments: &Map<String, Value>,
    create: bool,
) -> Result<Option<Workspace>> {
    let value = arguments
        .get("workspace_id")
        .context("workspace_id is required and must be an absolute folder path")?;
    let database = Database::open_config(config)?;
    let raw = value
        .as_str()
        .context("workspace_id must be an absolute folder path")?;
    if raw.is_empty() || raw.len() > 4096 || raw.contains('\0') {
        bail!("invalid workspace path")
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        bail!("workspace_id must be an absolute folder path; numeric IDs are not accepted")
    }
    if !path.exists() && create {
        // Check the nearest existing ancestor before making any folders. The
        // second canonical check rejects symlinks escaping the configured roots.
        let parent = path
            .ancestors()
            .find(|p| p.exists())
            .context("no existing workspace ancestor")?;
        canonical_workspace_path(config, parent)?;
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            bail!("do not use .. when creating a workspace folder")
        }
        fs::create_dir_all(path).context("create workspace folder")?;
    }
    let canonical = canonical_workspace_path(config, path)?;
    if create {
        return Ok(Some(database.ensure_workspace(&canonical)?));
    }
    let workspace = database
        .list_workspaces()?
        .into_iter()
        .find(|w| w.path == canonical)
        .context(
            "workspace is not registered; run bash, python or terminal_create in this folder first",
        )?;
    database.touch_workspace(workspace.id)?;
    Ok(Some(workspace))
}

fn scoped_terminal(
    config: &Config,
    args: &Map<String, Value>,
    database: &Database,
    id: i64,
) -> Result<Terminal> {
    let terminal = database.terminal_by_id(id)?;
    if let Some(workspace) = workspace_arg(config, args, false)? {
        if terminal.workspace_id != workspace.id {
            bail!("terminal does not belong to workspace_id")
        }
    } else {
        database.touch_workspace(terminal.workspace_id)?;
    }
    Ok(terminal)
}

fn tool_workspace_ensure(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    reject_unknown(args, &["workspace_id"])?;
    let workspace = workspace_arg(config, args, true)?.context("workspace_id is required")?;
    Ok(json!({"workspace":workspace}))
}

fn public_paths(config: &Config, value: &mut Value) -> Result<()> {
    let paths: HashMap<i64, String> = Database::open_config(config)?
        .list_workspaces()?
        .into_iter()
        .map(|w| (w.id, w.path.to_string_lossy().to_string()))
        .collect();
    fn visit(value: &mut Value, paths: &HashMap<i64, String>) {
        match value {
            Value::Object(object) => {
                if object.get("path").is_some_and(Value::is_string)
                    && object.get("id").is_some_and(Value::is_i64)
                {
                    object.insert("id".into(), object["path"].clone());
                    object.insert("workspace_id".into(), object["path"].clone());
                }
                if let Some(id) = object.get("workspace_id").and_then(Value::as_i64) {
                    if let Some(path) = paths.get(&id) {
                        object.insert("workspace_id".into(), json!(path));
                    }
                }
                for child in object.values_mut() {
                    visit(child, paths);
                }
            }
            Value::Array(items) => {
                for child in items {
                    visit(child, paths);
                }
            }
            _ => {}
        }
    }
    visit(value, &paths);
    Ok(())
}

fn limit_output(value: &mut Value, full: bool) {
    let output = value["output"].as_str().unwrap_or("").to_owned();
    let chars: Vec<char> = output.chars().collect();
    let total = value
        .get("output_chars")
        .and_then(Value::as_u64)
        .unwrap_or(chars.len() as u64);
    let preview = !full && chars.len() > 1000;
    let shown = if preview {
        chars[..200]
            .iter()
            .chain(chars[chars.len() - 800..].iter())
            .collect::<String>()
    } else {
        output
    };
    let shown_chars = shown.chars().count() as u64;
    value["output"] = json!(shown);
    value["output_chars"] = json!(total);
    value["full_output"] = json!(full);
    value["output_truncated"] = json!(shown_chars < total);
    value["truncated"] =
        json!(shown_chars < total || value.get("capture_limited") == Some(&json!(true)));
    value["omitted_chars"] = json!(total.saturating_sub(shown_chars));
    if preview {
        value["truncation_note"] = json!(
            "Output contains exactly the first 200 and last 800 characters; the middle is omitted. Prefer full_output=false to avoid context pollution. Use full_output=true only when needed."
        );
    } else if shown_chars < total {
        value["truncation_note"] = json!(
            "Full retained output returned; older middle content exceeded the safety retention limit. Save unlimited logs explicitly in your workspace when needed."
        );
    }
}

fn command_folder(config: &Config, terminal: &Terminal) -> PathBuf {
    std::env::var_os("WEBTERM_COMMAND_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| {
            config
                .database_path
                .parent()
                .unwrap_or(Path::new("."))
                .join("mcp-commands")
        })
        .join(terminal.session_id())
}

fn private_write(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    Ok(())
}

fn command_result(config: &Config, terminal: &Terminal, full: bool) -> Result<Option<Value>> {
    use std::io::Read;
    const MAX_RECORD_BYTES: u64 = 2 * 1024 * 1024;
    let path = command_folder(config, terminal).join("result.json");
    let record = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("open command output"),
    };
    let mut bytes = Vec::new();
    record.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        bail!("command output record exceeds safety limit")
    }
    let mut value: Value = serde_json::from_slice(&bytes).context("read command output")?;
    value["terminal_id"] = json!(terminal.id);
    value["workspace_id"] = json!(terminal.workspace_id);
    value["retained_output"] = json!(true);
    if terminal.status == "stopped" && value["running"] == true {
        value["running"] = json!(false);
        value["exit_code"] = Value::Null;
        value["interrupted"] = json!(true);
    }
    limit_output(&mut value, full);
    Ok(Some(value))
}

fn quote_shell(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn tool_command(config: &Config, name: &str, args: &Map<String, Value>) -> Result<Value> {
    tool_command_inner(config, name, args, false)
}
/// Start the existing tracked runner in an already-created, caller-owned terminal.
/// The caller owns failure cleanup and must never replay an ambiguous live launch.
pub(crate) fn launch_tracked_command(
    config: &Config,
    terminal: &Terminal,
    name: &str,
    source: &str,
    auto_close: bool,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let folder = command_folder(config, terminal);
    fs::create_dir_all(&folder)?;
    fs::set_permissions(folder.parent().unwrap(), fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700))?;
    private_write(
        &folder.join("runner.py"),
        include_bytes!("command_runner.py"),
    )?;
    private_write(
        &folder.join(if name == "bash" {
            "source.sh"
        } else {
            "source.py"
        }),
        source.as_bytes(),
    )?;
    private_write(
        &folder.join("spec.json"),
        serde_json::to_string(&json!({"language":name}))?.as_bytes(),
    )?;
    private_write(&folder.join("result.json"),serde_json::to_string(&json!({"language":name,"running":true,"exit_code":null,"output":"","output_chars":0,"starting":true}))?.as_bytes())?;
    let launch = format!(
        "python3 {} {}{}",
        quote_shell(&folder.join("runner.py").to_string_lossy()),
        quote_shell(&folder.to_string_lossy()),
        if auto_close { "; exit" } else { "" }
    );
    TerminalManager::new(config)?.write(terminal.session_id(), &launch, true)
}

fn tool_command_inner(
    config: &Config,
    name: &str,
    args: &Map<String, Value>,
    auto_close: bool,
) -> Result<Value> {
    let key = if name == "bash" { "command" } else { "code" };
    reject_unknown(args, &["workspace_id", key, "wait_s", "full_output"])?;
    let source = required_string(args, key)?;
    if source.trim().is_empty() || source.len() > 32768 {
        bail!("source must be nonempty and at most 32768 UTF-8 bytes")
    }
    let full = optional_bool(args, "full_output", false)?;
    let wait = args
        .get("wait_s")
        .map(|v| v.as_f64().context("wait_s must be a number"))
        .transpose()?
        .unwrap_or(20.0);
    if !wait.is_finite() || !(0.0..=20.0).contains(&wait) {
        bail!("wait_s must be between 0 and 20 seconds")
    }
    if !args.contains_key("workspace_id") {
        bail!("workspace_id is required")
    }
    let created = tool_terminal_create(
        config,
        json!({"workspace_id":args["workspace_id"],"cols":160,"rows":45})
            .as_object()
            .unwrap(),
    )?;
    let terminal_id = created["terminal"]["id"]
        .as_i64()
        .context("new terminal ID")?;
    let database = Database::open_config(config)?;
    let terminal = database.terminal_by_id(terminal_id)?;
    launch_tracked_command(config, &terminal, name, source, auto_close)?;
    let began = Instant::now();
    loop {
        let value =
            command_result(config, &terminal, full)?.context("command output record missing")?;
        if value["running"] == false || began.elapsed().as_secs_f64() >= wait {
            return Ok(value);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Durable ordinary Bash; retire only its own shell after the collector exits.
pub(crate) fn durable_shell(config: &Config, source: &str, workspace: &Path) -> Result<Value> {
    let mut raw = tool_command_inner(
        config,
        "bash",
        json!({"workspace_id":workspace,"command":source,"wait_s":20,"full_output":true})
            .as_object()
            .unwrap(),
        true,
    )?;
    public_paths(config, &mut raw)?;
    let parsed = crate::webterm_cmd::parse("read 1")?;
    Ok(crate::webterm_cmd::compact_output(&raw, &parsed))
}

const LEGACY_TOOL_NAMES: [&str; 13] = [
    "get_image",
    "workspace_ensure",
    "bash",
    "python",
    "terminal_read",
    "status",
    "workspace_list",
    "terminal_list",
    "terminal_create",
    "terminal_capture",
    "terminal_write",
    "terminal_resize",
    "terminal_stop",
];

#[cfg(test)]
fn legacy_tool_definitions() -> Vec<Value> {
    let read_only = json!({
        "readOnlyHint":true,
        "destructiveHint":false,
        "idempotentHint":true,
        "openWorldHint":false
    });
    let mut definitions = vec![
        tool_definition(
            "status",
            "WebTerm status",
            "Return bounded service, workspace, and terminal status counts.",
            object_schema(json!({}), &[]),
            json!({"type":"object"}),
            read_only.clone(),
        ),
        tool_definition(
            "workspace_list",
            "List workspaces",
            "List configured workspaces with their existing terminal records.",
            object_schema(json!({}), &[]),
            json!({"type":"object"}),
            read_only.clone(),
        ),
        tool_definition(
            "terminal_list",
            "List terminals",
            "List terminal records, optionally within one workspace.",
            object_schema(json!({"workspace_id":{"type":"integer","minimum":1}}), &[]),
            json!({"type":"object"}),
            read_only.clone(),
        ),
        tool_definition(
            "terminal_create",
            "Create terminal",
            "Create a persistent terminal in an existing workspace. Omit name to atomically choose the first available positive integer.",
            object_schema(
                json!({
                    "workspace_id":{"type":"integer","minimum":1},
                    "name":{"type":"string","minLength":1,"maxLength":64},
                    "cols":{"type":"integer","minimum":2,"maximum":MAX_TERMINAL_COLUMNS,"default":80},
                    "rows":{"type":"integer","minimum":2,"maximum":MAX_TERMINAL_ROWS,"default":24}
                }),
                &["workspace_id"],
            ),
            json!({"type":"object"}),
            json!({
                "readOnlyHint":false,
                "destructiveHint":false,
                "idempotentHint":false,
                "openWorldHint":false
            }),
        ),
        tool_definition(
            "terminal_capture",
            "Capture terminal",
            "Capture recent visible terminal output. Results are capped at 256 KiB.",
            object_schema(
                json!({
                    "terminal_id":{"type":"integer","minimum":1},
                    "lines":{"type":"integer","minimum":1,"maximum":MAX_CAPTURE_LINES,"default":100}
                }),
                &["terminal_id"],
            ),
            json!({"type":"object"}),
            read_only,
        ),
        tool_definition(
            "terminal_write",
            "Write to terminal",
            "Send up to 64 KiB of literal UTF-8 data to a running terminal and optionally press Enter. The terminal may execute the supplied input.",
            object_schema(
                json!({
                    "terminal_id":{"type":"integer","minimum":1},
                    "data":{"type":"string","maxLength":MAX_WRITE_BYTES},
                    "enter":{"type":"boolean","default":false}
                }),
                &["terminal_id", "data"],
            ),
            json!({"type":"object"}),
            json!({
                "readOnlyHint":false,
                "destructiveHint":true,
                "idempotentHint":false,
                "openWorldHint":true
            }),
        ),
        tool_definition(
            "terminal_resize",
            "Resize terminal",
            "Set bounded dimensions for a running terminal window.",
            object_schema(
                json!({
                    "terminal_id":{"type":"integer","minimum":1},
                    "cols":{"type":"integer","minimum":2,"maximum":MAX_TERMINAL_COLUMNS},
                    "rows":{"type":"integer","minimum":2,"maximum":MAX_TERMINAL_ROWS}
                }),
                &["terminal_id", "cols", "rows"],
            ),
            json!({"type":"object"}),
            json!({
                "readOnlyHint":false,
                "destructiveHint":false,
                "idempotentHint":true,
                "openWorldHint":false
            }),
        ),
        tool_definition(
            "terminal_stop",
            "Stop terminal",
            "Stop a native PTY or live legacy tmux session and retain its database record with stopped status.",
            object_schema(
                json!({"terminal_id":{"type":"integer","minimum":1}}),
                &["terminal_id"],
            ),
            json!({"type":"object"}),
            json!({
                "readOnlyHint":false,
                "destructiveHint":true,
                "idempotentHint":true,
                "openWorldHint":false
            }),
        ),
    ];
    let workspace = json!({"type":"string","minLength":1,"maxLength":4096,"description":"Absolute folder path, e.g. /home/dev/project/app. Canonical aliases share one workspace."});
    let full = json!({"type":"boolean","default":false,"description":"Prefer false to avoid context pollution. True bypasses the 1000-character preview, not retained-output safety limits."});
    for tool in &mut definitions {
        if tool["name"]
            .as_str()
            .is_some_and(|n| n.starts_with("terminal_"))
        {
            tool["inputSchema"]["properties"]["workspace_id"] = workspace.clone();
            let required = tool["inputSchema"]["required"].as_array_mut().unwrap();
            if !required.contains(&json!("workspace_id")) {
                required.push(json!("workspace_id"));
            }
        }
        if tool["name"] == "terminal_capture" {
            tool["inputSchema"]["properties"]["full_output"] = full.clone();
            tool["description"] = json!(
                "Read retained command output, or recent visible screen output for ordinary terminals. Default preview is first 200 plus last 800 characters. Prefer full_output=false."
            );
        }
        if tool["name"] == "terminal_create" {
            tool["description"] = json!(
                "Create a persistent terminal in the workspace folder, registering it once and showing it in WebTerm."
            );
        }
    }
    let mut read = definitions
        .iter()
        .find(|d| d["name"] == "terminal_capture")
        .unwrap()
        .clone();
    read["name"] = json!("terminal_read");
    read["title"] = json!("Read terminal");
    definitions.push(read);
    definitions.push(tool_definition("workspace_ensure","Open workspace","Register an absolute folder once, creating it within allowed roots when missing. Appears in WebTerm.",object_schema(json!({"workspace_id":workspace.clone()}), &["workspace_id"]),json!({"type":"object"}),json!({"readOnlyHint":false,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false})));
    for (name, key) in [("bash", "command"), ("python", "code")] {
        let mut properties = json!({"workspace_id":workspace.clone(),"wait_s":{"type":"number","minimum":0,"maximum":20,"default":20},"full_output":full.clone()});
        properties[key] = json!({"type":"string","minLength":1,"maxLength":32768});
        definitions.push(tool_definition(name,name,"Build, test and debug in a persistent virtual terminal in workspace_id. Wait up to 20 seconds by default; return output and exit_code when complete, otherwise a running terminal_id. Prefer full_output=false.",object_schema(properties,&["workspace_id",key]),json!({"type":"object"}),json!({"readOnlyHint":false,"destructiveHint":true,"idempotentHint":false,"openWorldHint":true})));
    }
    definitions.push(tool_definition("get_image","Get image","Return one PNG/JPEG/GIF/WebP file as native MCP image content so the client can see it. JPEG quality 90 at original resolution by default (preferred); jpeg=false returns the original file. Path is confined to workspace_id; max 16 MiB and 32 megapixels. No shell or file upload.",object_schema(json!({"workspace_id":workspace.clone(),"path":{"type":"string","minLength":1,"maxLength":4096},"jpeg":{"type":"boolean","default":true,"description":"Default true: JPEG quality 90 at original resolution (preferred). false returns the original file bytes."},"task":{"type":"string","minLength":1,"maxLength":80},"summary":{"type":"string","minLength":7,"maxLength":2048}}), &["workspace_id","path","task","summary"]),json!({"type":"object"}),json!({"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false})));
    for tool in &mut definitions {
        if matches!(
            tool["name"].as_str(),
            Some("bash" | "python" | "terminal_write" | "terminal_read" | "terminal_capture")
        ) {
            tool["inputSchema"]["properties"]["task"] = json!({"type":"string","minLength":1,"maxLength":80,"description":"Simple task name. Reuse it across calls for this task in this workspace."});
            tool["inputSchema"]["properties"]["summary"] = json!({"type":"string","minLength":7,"maxLength":240,"description":"Quality score n/100 (100 = perfect), then a short action description containing fewer than 20 words. Example: 70/100 Testing query proxy resources."});
            let required = tool["inputSchema"]["required"].as_array_mut().unwrap();
            required.push(json!("task"));
            required.push(json!("summary"));
        }
    }
    for tool in &mut definitions {
        let name = tool["name"].as_str().unwrap().to_owned();
        if matches!(name.as_str(), "terminal_read" | "terminal_capture") {
            tool["inputSchema"]["properties"]["filter_cmd"] = json!({"type":"string","minLength":1,"maxLength":4096,
                "description":"Optional Bash filter on the full retained terminal text via stdin, before preview. Examples: grep -i error; tail -c 500; python3 -c 'import sys; print(sys.stdin.read()[-500:],end=\"\")'. Runs in workspace, separate from live PTY, at most 5 seconds. Has shell permissions, not a sandbox."});
            tool["annotations"]["readOnlyHint"] = json!(false);
            tool["annotations"]["destructiveHint"] = json!(true);
            tool["annotations"]["openWorldHint"] = json!(true);
            tool["annotations"]["idempotentHint"] = json!(false);
        }
        tool["outputSchema"] = crate::output_contracts::schema(&name);
    }
    definitions
}

pub(crate) fn validate_tracking(task: &Value, summary: &Value) -> Result<()> {
    let task = task.as_str().context("task must be a simple task name")?;
    if task.trim().is_empty() || task.chars().count() > 80 || task.chars().any(char::is_control) {
        bail!("task must be a single-line name of 1..80 characters");
    }
    let summary = summary
        .as_str()
        .context("summary must be a quality score n/100 followed by a description")?;
    if summary.chars().count() > 2048 || summary.chars().any(char::is_control) {
        bail!("summary must be one line of at most 2048 characters");
    }
    let fields = summary.split_whitespace().collect::<Vec<_>>();
    if !(2..50).contains(&fields.len()) {
        bail!("summary must contain fewer than 50 words total");
    }
    let number = fields[0]
        .strip_suffix("/100")
        .context("summary must start with a quality score n/100")?;
    if number.is_empty()
        || (number.len() > 2 && number != "100")
        || !number.bytes().all(|b| b.is_ascii_digit())
        || number.parse::<u16>()? > 100
    {
        bail!("summary quality score must be 0..100/100");
    }
    Ok(())
}

fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type":"object",
        "properties":properties,
        "required":required,
        "additionalProperties":false
    })
}

fn tool_definition(
    name: &str,
    title: &str,
    description: &str,
    input_schema: Value,
    output_schema: Value,
    mut annotations: Value,
) -> Value {
    annotations["title"] = json!(title);
    json!({
        "name":name,
        "title":title,
        "description":description,
        "inputSchema":input_schema,
        "outputSchema":output_schema,
        "annotations":annotations
    })
}

fn terminal_json(terminal: &Terminal, manager: Option<&TerminalManager>) -> Value {
    let runtime_pid = if terminal.backend() == "native-pty"
        && matches!(terminal.status.as_str(), "running" | "starting")
    {
        manager
            .and_then(|manager| manager.native().info(terminal.session_id()).ok())
            .map(|info| info.pid)
    } else {
        None
    };
    json!({
        "id":terminal.id,
        "workspace_id":terminal.workspace_id,
        "name":terminal.name,
        "session_id":terminal.session_id(),
        "backend":terminal.backend(),
        "runtime_pid":runtime_pid,
        "status":terminal.status,
        "created_at":terminal.created_at,
        "updated_at":terminal.updated_at
    })
}

fn tool_success(result: Value) -> Value {
    let text = serde_json::to_string_pretty(&result)
        .unwrap_or_else(|_| "Tool completed successfully.".to_owned());
    json!({
        "content":[{"type":"text","text":text}],
        "structuredContent":result,
        "isError":false
    })
}

fn tool_error(message: &str) -> Value {
    let text = crate::output_preview::shorten(&format!("Error: {message}"), 1000);
    json!({"content":[{"type":"text","text":text}],"isError":true})
}

fn reject_unknown(arguments: &Map<String, Value>, allowed: &[&str]) -> Result<()> {
    if let Some(name) = arguments
        .keys()
        .find(|name| !allowed.contains(&name.as_str()))
    {
        bail!("unknown argument {name:?}")
    }
    Ok(())
}

fn required_positive_i64(arguments: &Map<String, Value>, name: &str) -> Result<i64> {
    arguments
        .get(name)
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .with_context(|| format!("{name} must be a positive integer"))
}

#[allow(dead_code)]
fn optional_positive_i64(arguments: &Map<String, Value>, name: &str) -> Result<Option<i64>> {
    match arguments.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_i64()
            .filter(|value| *value > 0)
            .map(Some)
            .with_context(|| format!("{name} must be a positive integer")),
    }
}

fn required_string<'a>(arguments: &'a Map<String, Value>, name: &str) -> Result<&'a str> {
    arguments
        .get(name)
        .and_then(Value::as_str)
        .with_context(|| format!("{name} must be a string"))
}

fn optional_string<'a>(arguments: &'a Map<String, Value>, name: &str) -> Result<Option<&'a str>> {
    match arguments.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .with_context(|| format!("{name} must be a string")),
    }
}

fn optional_bool(arguments: &Map<String, Value>, name: &str, default: bool) -> Result<bool> {
    match arguments.get(name) {
        None => Ok(default),
        Some(value) => value
            .as_bool()
            .with_context(|| format!("{name} must be a boolean")),
    }
}

fn bounded_u16(
    arguments: &Map<String, Value>,
    name: &str,
    default: u16,
    minimum: u64,
    maximum: u64,
) -> Result<u16> {
    let value = match arguments.get(name) {
        Some(value) => value
            .as_u64()
            .with_context(|| format!("{name} must be an integer"))?,
        None if default >= minimum as u16 => return Ok(default),
        None => bail!("{name} is required"),
    };
    if !(minimum..=maximum).contains(&value) {
        bail!("{name} must be between {minimum} and {maximum}")
    }
    Ok(value as u16)
}

fn validate_terminal_name(name: &str) -> Result<()> {
    let length = name.chars().count();
    if !(1..=64).contains(&length) || name.trim() != name {
        bail!("name must contain 1-64 characters with no leading or trailing whitespace")
    }
    if name.chars().any(char::is_control) {
        bail!("name must not contain control characters")
    }
    Ok(())
}

fn truncate_utf8(mut value: String, maximum: usize) -> (String, bool) {
    if value.len() <= maximum {
        return (value, false);
    }
    let mut boundary = maximum;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    value.truncate(boundary);
    (value, true)
}

fn supplied_query_password(query: Option<&str>) -> Option<&str> {
    let query = query?;
    let mut supplied = None;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if key != "passwd" && key != "password" {
            continue;
        }
        if supplied.replace(value).is_some() {
            return None;
        }
    }
    supplied
}

fn passwords_equal(supplied: &str, expected: &str) -> bool {
    supplied.len() == expected.len() && bool::from(supplied.as_bytes().ct_eq(expected.as_bytes()))
}

fn verify_password_hash(supplied: &str, hash: &str) -> bool {
    let Ok(hash) = PasswordHash::new(hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(supplied.as_bytes(), &hash)
        .is_ok()
}

fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    let supplied = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
        .map(|(_, token)| token);
    supplied
        .filter(|value| value.len() == expected.len())
        .is_some_and(|value| bool::from(value.as_bytes().ct_eq(expected.as_bytes())))
}

fn trusted_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Some(origin) = origin.to_str().ok() else {
        return false;
    };
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let same_origin = origin == format!("https://{host}") || origin == format!("http://{host}");
    let cross_site = headers
        .get("sec-fetch-site")
        .is_some_and(|value| value == "cross-site");
    same_origin && !cross_site
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
}

fn accepts_json(headers: &HeaderMap) -> bool {
    if !headers.contains_key(header::ACCEPT) {
        return true;
    }
    headers.get_all(header::ACCEPT).iter().any(|value| {
        value.to_str().ok().is_some_and(|value| {
            value.split(',').any(|item| {
                let mut pieces = item.split(';');
                let media_type = pieces.next().unwrap_or_default().trim();
                let rejected = pieces.any(|parameter| {
                    let parameter = parameter.trim();
                    parameter.split_once('=').is_some_and(|(name, quality)| {
                        name.trim().eq_ignore_ascii_case("q")
                            && quality
                                .trim()
                                .parse::<f32>()
                                .is_ok_and(|quality| quality <= 0.0)
                    })
                });
                !rejected
                    && (media_type.eq_ignore_ascii_case("application/json")
                        || media_type.eq_ignore_ascii_case("application/*")
                        || media_type == "*/*")
            })
        })
    })
}

fn protocol_version_header(headers: &HeaderMap) -> Option<std::result::Result<&str, ()>> {
    headers
        .get("mcp-protocol-version")
        .map(|value| value.to_str().map_err(|_| ()))
}

fn plain_error(status: StatusCode, message: &'static str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        message,
    )
        .into_response()
}

fn rpc_response(status: StatusCode, message: Value) -> Response {
    (status, Json(message)).into_response()
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

type RpcResult = std::result::Result<Value, RpcFailure>;

#[derive(Debug)]
struct RpcFailure {
    code: i64,
    message: String,
}

impl RpcFailure {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(-32602, format!("Invalid params: {}", message.into()))
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{Body, to_bytes},
        http::{HeaderName, Method, Request},
    };
    use tempfile::TempDir;
    use tower::ServiceExt;

    use super::*;

    const TOKEN: &str = "test-mcp-token-0123456789abcdef";

    fn test_config(temp: &TempDir) -> Config {
        Config {
            database_path: temp.path().join("state.db"),
            tmux_socket: temp.path().join("tmux.sock"),
            workspace_roots: vec![temp.path().to_owned()],
            auth_token: Some(TOKEN.to_owned()),
            ..Config::default()
        }
    }

    fn request(body: Value) -> Request<Body> {
        Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    async fn json_body(response: Response) -> Value {
        let bytes = to_bytes(response.into_body(), MAX_REQUEST_BYTES * 8)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn authentication_origin_and_method_are_enforced() {
        let temp = TempDir::new().unwrap();
        let app = router(test_config(&temp));

        let missing = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .unwrap();
        let response = app.clone().oneshot(missing).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers().contains_key(header::WWW_AUTHENTICATE));
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-store, no-cache, must-revalidate"
        );

        let mut bad_origin = request(json!({"jsonrpc":"2.0","id":1,"method":"ping"}));
        bad_origin
            .headers_mut()
            .insert(header::HOST, HeaderValue::from_static("webterm.test"));
        bad_origin.headers_mut().insert(
            header::ORIGIN,
            HeaderValue::from_static("https://attacker.test"),
        );
        assert_eq!(
            app.clone().oneshot(bad_origin).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );

        let get = Request::builder()
            .method(Method::GET)
            .uri("/mcp/")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(get).await.unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()[header::ALLOW], "POST");
    }

    #[tokio::test]
    async fn query_password_can_authenticate_without_authorization_header() {
        let temp = TempDir::new().unwrap();
        let mut config = test_config(&temp);
        config.web_password = Some("test-password".to_owned());
        let app = router(config);

        let request = Request::builder()
            .method(Method::POST)
            .uri("/mcp?password=test-password")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await["result"], json!({}));

        let wrong = Request::builder()
            .method(Method::POST)
            .uri("/mcp?password=wrong")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(wrong).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        let duplicate = Request::builder()
            .method(Method::POST)
            .uri("/mcp?password=test-password&password=test-password")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#))
            .unwrap();
        assert_eq!(
            app.oneshot(duplicate).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn query_password_can_authenticate_with_browser_password_hash() {
        use argon2::{PasswordHasher, password_hash::SaltString};

        let temp = TempDir::new().unwrap();
        let config = test_config(&temp);
        let salt = SaltString::generate(&mut rand_core::OsRng);
        let hash = Argon2::default()
            .hash_password(b"test-password", &salt)
            .unwrap()
            .to_string();
        let app = router_with_password_hash(config, Some(hash));

        let request = Request::builder()
            .method(Method::POST)
            .uri("/mcp?password=test-password")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await["result"], json!({}));

        let wrong = Request::builder()
            .method(Method::POST)
            .uri("/mcp?password=wrong")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#))
            .unwrap();
        assert_eq!(
            app.oneshot(wrong).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn missing_server_token_is_service_unavailable() {
        let temp = TempDir::new().unwrap();
        let mut config = test_config(&temp);
        config.auth_token = None;
        let response = router(config)
            .oneshot(request(json!({"jsonrpc":"2.0","id":1,"method":"ping"})))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn transport_media_types_and_protocol_header_are_checked() {
        let temp = TempDir::new().unwrap();
        let app = router(test_config(&temp));
        let mut unacceptable = request(json!({"jsonrpc":"2.0","id":1,"method":"ping"}));
        unacceptable.headers_mut().insert(
            header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        );
        assert_eq!(
            app.clone().oneshot(unacceptable).await.unwrap().status(),
            StatusCode::NOT_ACCEPTABLE
        );

        let mut wrong_type = request(json!({"jsonrpc":"2.0","id":1,"method":"ping"}));
        wrong_type
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        assert_eq!(
            app.clone().oneshot(wrong_type).await.unwrap().status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );

        let mut wrong_version = request(json!({"jsonrpc":"2.0","id":1,"method":"ping"}));
        wrong_version.headers_mut().insert(
            HeaderName::from_static("mcp-protocol-version"),
            HeaderValue::from_static("2099-01-01"),
        );
        let response = app.oneshot(wrong_version).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(json_body(response).await["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn body_limit_applies_after_authentication_and_trailing_slash_works() {
        let temp = TempDir::new().unwrap();
        let app = router(test_config(&temp));
        let oversized = "x".repeat(MAX_REQUEST_BYTES + 1);
        let missing_auth = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(oversized.clone()))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(missing_auth).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        let too_large = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json")
            .body(Body::from(oversized))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(too_large).await.unwrap().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );

        let mut ping = request(json!({"jsonrpc":"2.0","id":"slash","method":"ping"}));
        *ping.uri_mut() = "/mcp/".parse().unwrap();
        ping.headers_mut()
            .insert(header::HOST, HeaderValue::from_static("webterm.test"));
        ping.headers_mut().insert(
            header::ORIGIN,
            HeaderValue::from_static("https://webterm.test"),
        );
        let response = app.oneshot(ping).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let body = json_body(response).await;
        assert_eq!(body["id"], "slash");
        assert_eq!(body["result"], json!({}));
    }

    #[tokio::test]
    async fn initialize_negotiates_supported_versions_and_known_fallback() {
        let temp = TempDir::new().unwrap();
        let app = router(test_config(&temp));
        for version in SUPPORTED_PROTOCOL_VERSIONS {
            let response = app
                .clone()
                .oneshot(request(json!({
                    "jsonrpc":"2.0","id":version,"method":"initialize",
                    "params":{"protocolVersion":version,"capabilities":{},"clientInfo":{"name":"test","version":"1"}}
                })))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = json_body(response).await;
            assert_eq!(body["id"], version);
            assert_eq!(body["result"]["protocolVersion"], version);
            assert_eq!(
                body["result"]["capabilities"]["tools"]["listChanged"],
                false
            );
        }
        let response = app
            .oneshot(request(json!({
                "jsonrpc":"2.0","id":9,"method":"initialize",
                "params":{"protocolVersion":"unknown","capabilities":{},"clientInfo":{"name":"test","version":"1"}}
            })))
            .await
            .unwrap();
        assert_eq!(
            json_body(response).await["result"]["protocolVersion"],
            LATEST_PROTOCOL_VERSION
        );
    }

    #[tokio::test]
    async fn notifications_and_json_rpc_errors_preserve_contract() {
        let temp = TempDir::new().unwrap();
        let app = router(test_config(&temp));
        let response = app
            .clone()
            .oneshot(request(json!({
                "jsonrpc":"2.0","method":"notifications/initialized"
            })))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(to_bytes(response.into_body(), 1).await.unwrap().is_empty());

        let malformed = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{"))
            .unwrap();
        let response = app.clone().oneshot(malformed).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = json_body(response).await;
        assert_eq!(body["id"], Value::Null);
        assert_eq!(body["error"]["code"], -32700);

        for (payload, code) in [
            (json!({"jsonrpc":"1.0","id":1,"method":"ping"}), -32600),
            (
                json!({"jsonrpc":"2.0","id":"x","method":"ping","params":[]}),
                -32602,
            ),
            (json!({"jsonrpc":"2.0","id":7,"method":"unknown"}), -32601),
        ] {
            let body = json_body(app.clone().oneshot(request(payload)).await.unwrap()).await;
            assert_eq!(body["error"]["code"], code);
        }
    }

    #[tokio::test]
    async fn tools_are_annotated_and_workspace_results_are_bounded_structures() {
        let temp = TempDir::new().unwrap();
        let config = test_config(&temp);
        let database = Database::open_config(&config).unwrap();
        database.create_workspace("Fixture", temp.path()).unwrap();
        let app = router(config);

        let listed = json_body(
            app.clone()
                .oneshot(request(
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
                ))
                .await
                .unwrap(),
        )
        .await;
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 4 + usize::from(cfg!(target_os = "linux")));
        let stop = tools.iter().find(|tool| tool["name"] == "webterm").unwrap();
        assert_eq!(stop["annotations"]["destructiveHint"], true);
        assert_eq!(stop["annotations"]["idempotentHint"], false);
        assert_eq!(stop["inputSchema"]["additionalProperties"], false);

        let call = json_body(
            app.oneshot(request(json!({
                "jsonrpc":"2.0","id":"list","method":"tools/call",
                "params":{"name":"workspace_list","arguments":{}}
            })))
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(call["id"], "list");
        assert_eq!(call["result"]["isError"], false);
        assert_eq!(
            call["result"]["structuredContent"]["workspaces"][0]["name"],
            "Fixture"
        );
        assert_eq!(
            call["result"]["structuredContent"]["workspaces"][0]["terminals"],
            json!([])
        );
    }

    #[tokio::test]
    async fn unknown_tools_are_rpc_errors_and_known_tool_validation_is_error_result() {
        let temp = TempDir::new().unwrap();
        let app = router(test_config(&temp));
        let unknown = json_body(
            app.clone()
                .oneshot(request(json!({
                    "jsonrpc":"2.0","id":41,"method":"tools/call",
                    "params":{"name":"not_a_tool","arguments":{}}
                })))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(unknown["id"], 41);
        assert_eq!(unknown["error"]["code"], -32602);

        let invalid = json_body(
            app.clone()
                .oneshot(request(json!({
                    "jsonrpc":"2.0","id":42,"method":"tools/call",
                    "params":{"name":"terminal_create","arguments":{"workspace_id":0,"name":"valid-name"}}
                })))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(invalid["result"]["isError"], true);
        assert!(
            invalid["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("absolute folder path")
        );

        let database = Database::open(&temp.path().join("state.db")).unwrap();
        assert!(database.list_terminals(None).unwrap().is_empty());
    }

    #[tokio::test]
    async fn terminal_creation_rolls_back_reservation_when_tmux_setup_fails() {
        let temp = TempDir::new().unwrap();
        let mut config = test_config(&temp);
        let database = Database::open_config(&config).unwrap();
        let workspace = database.create_workspace("Fixture", temp.path()).unwrap();
        config.tmux_socket = "relative-tmux.sock".into();
        let app = router(config);
        let response = json_body(
            app.oneshot(request(json!({
                "jsonrpc":"2.0","id":51,"method":"tools/call",
                "params":{"name":"terminal_create","arguments":{"workspace_id":workspace.path,"name":"rollback-test"}}
            })))
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(response["result"]["isError"], true);
        assert!(
            response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("absolute path")
        );

        let database = Database::open(&temp.path().join("state.db")).unwrap();
        assert!(database.list_terminals(None).unwrap().is_empty());
    }

    #[test]
    fn utf8_truncation_preserves_character_boundaries_and_accept_quality_is_honored() {
        let (value, truncated) = truncate_utf8("ab界cd".to_owned(), 4);
        assert_eq!(value, "ab");
        assert!(truncated);

        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("application/json;q=0.0, text/event-stream"),
        );
        assert!(!accepts_json(&headers));
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("application/json;q=0.5, text/event-stream"),
        );
        assert!(accepts_json(&headers));
    }
}

#[cfg(test)]
mod path_command_tests {
    use super::*;
    use tempfile::TempDir;

    fn config(temp: &TempDir) -> Config {
        let root = temp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        Config {
            database_path: temp.path().join("db.sqlite"),
            workspace_roots: vec![root],
            ..Config::default()
        }
    }

    #[test]
    fn workspace_canonical_identity_and_duplicate_basename() {
        let temp = TempDir::new().unwrap();
        let config = config(&temp);
        let a = temp.path().join("root/a/app");
        let b = temp.path().join("root/b/app");
        let args = json!({"workspace_id":a});
        let first = workspace_arg(&config, args.as_object().unwrap(), true)
            .unwrap()
            .unwrap();
        let second = workspace_arg(&config, args.as_object().unwrap(), true)
            .unwrap()
            .unwrap();
        assert_eq!(first.id, second.id);
        let other = workspace_arg(
            &config,
            json!({"workspace_id":b}).as_object().unwrap(),
            true,
        )
        .unwrap()
        .unwrap();
        assert_ne!(first.id, other.id);
        assert_ne!(first.name, other.name);
        std::os::unix::fs::symlink(&a, temp.path().join("root/alias")).unwrap();
        let alias = workspace_arg(
            &config,
            json!({"workspace_id":temp.path().join("root/alias")})
                .as_object()
                .unwrap(),
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(alias.id, first.id);
    }

    #[test]
    fn workspace_rejects_escape_before_creating_folders() {
        let temp = TempDir::new().unwrap();
        let config = config(&temp);
        let denied = temp.path().join("outside/missing");
        assert!(
            workspace_arg(
                &config,
                json!({"workspace_id":denied}).as_object().unwrap(),
                true
            )
            .is_err()
        );
        assert!(!denied.exists());
        for raw in [
            "relative".to_owned(),
            temp.path().join("root/../escape").display().to_string(),
        ] {
            assert!(
                workspace_arg(
                    &config,
                    json!({"workspace_id":raw}).as_object().unwrap(),
                    true
                )
                .is_err()
            );
        }
        std::os::unix::fs::symlink(temp.path(), temp.path().join("root/escape-link")).unwrap();
        assert!(
            workspace_arg(
                &config,
                json!({"workspace_id":temp.path().join("root/escape-link/new")})
                    .as_object()
                    .unwrap(),
                true
            )
            .is_err()
        );
        assert!(!temp.path().join("new").exists());
    }

    #[test]
    fn preview_is_exact_unicode_first_200_last_800() {
        for len in [0, 100, 1000, 1001, 10000] {
            let text = "🙂".repeat(len);
            let mut value = json!({"output":text});
            limit_output(&mut value, false);
            assert_eq!(
                value["output"].as_str().unwrap().chars().count(),
                len.min(1000)
            );
            assert_eq!(value["omitted_chars"], len.saturating_sub(1000));
        }
        let text = format!("{}{}{}", "a".repeat(200), "M".repeat(6000), "z".repeat(800));
        let mut value = json!({"output":text});
        limit_output(&mut value, false);
        assert_eq!(
            value["output"],
            format!("{}{}", "a".repeat(200), "z".repeat(800))
        );
        let mut value = json!({"output":text});
        limit_output(&mut value, true);
        assert_eq!(value["output"], text);
        assert_eq!(value["output_truncated"], false);
    }

    #[test]
    fn concurrent_workspace_registration_is_unique() {
        let temp = TempDir::new().unwrap();
        let config = config(&temp);
        let path = temp.path().join("root/shared");
        fs::create_dir(&path).unwrap();
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let config = config.clone();
                let path = path.clone();
                std::thread::spawn(move || {
                    workspace_arg(
                        &config,
                        json!({"workspace_id":path}).as_object().unwrap(),
                        true,
                    )
                    .unwrap()
                    .unwrap()
                    .id
                })
            })
            .collect();
        let ids: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        assert!(ids.iter().all(|id| *id == ids[0]));
        assert_eq!(
            Database::open_config(&config)
                .unwrap()
                .list_workspaces()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn advertised_commands_wait_twenty_seconds_and_scope_all_terminals() {
        for tool in legacy_tool_definitions() {
            let name = tool["name"].as_str().unwrap();
            if name.starts_with("terminal_") || name == "bash" || name == "python" {
                assert_eq!(
                    tool["inputSchema"]["properties"]["workspace_id"]["type"],
                    "string"
                );
                assert!(
                    tool["inputSchema"]["required"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("workspace_id"))
                );
            }
            if name == "bash" || name == "python" {
                assert_eq!(tool["inputSchema"]["properties"]["wait_s"]["default"], 20);
                assert_eq!(
                    tool["inputSchema"]["properties"]["full_output"]["default"],
                    false
                );
            }
        }
    }
}

#[cfg(test)]
mod task_tracking_tests {
    use super::*;
    #[test]
    fn tracked_schema_is_required() {
        for d in legacy_tool_definitions() {
            if matches!(
                d["name"].as_str(),
                Some("bash" | "python" | "terminal_read" | "terminal_capture" | "terminal_write")
            ) {
                for key in ["task", "summary", "workspace_id"] {
                    assert!(
                        d["inputSchema"]["required"]
                            .as_array()
                            .unwrap()
                            .contains(&json!(key))
                    );
                }
            }
        }
    }
    #[test]
    fn quality_score_and_word_limits() {
        for n in [0, 35, 100] {
            assert!(
                validate_tracking(
                    &json!("Query preview"),
                    &json!(format!("{n}/100 Checking paths"))
                )
                .is_ok()
            );
        }
        for text in [
            "101/100 Checking",
            "-1/100 Checking",
            "25/100",
            "35/100 two\nlines",
        ] {
            assert!(validate_tracking(&json!("Task"), &json!(text)).is_err());
        }
        assert!(
            validate_tracking(
                &json!("Task"),
                &json!(format!("35/100 {}", "word ".repeat(49)))
            )
            .is_err()
        );
    }
    #[test]
    fn workspace_numeric_and_missing_fail() {
        let c = Config::default();
        assert!(
            execute_tool(
                &c,
                "terminal_list",
                &serde_json::from_value(json!({"workspace_id":1})).unwrap()
            )
            .is_err()
        );
        assert!(execute_tool(&c, "terminal_list", &Map::new()).is_err());
    }
}

#[cfg(test)]
mod compact_tests {
    use super::*;
    use tempfile::TempDir;

    fn config(t: &TempDir) -> Config {
        Config {
            database_path: t.path().join("state.db"),
            runtime_socket: t.path().join("runtime.sock"),
            workspace_roots: vec![t.path().into()],
            ..Config::default()
        }
    }
    #[test]
    fn discovery_is_small_and_honestly_annotated() {
        let current = tool_definitions();
        let old = legacy_tool_definitions();
        assert_eq!(
            current
                .iter()
                .map(|t| t["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "webterm",
                "get_image",
                "get_textfiles",
                "get_audios",
                #[cfg(target_os = "linux")]
                "computer_use",
            ]
        );
        assert_eq!(current[0]["inputSchema"]["required"], json!(["action"]));
        assert_eq!(
            current[0]["inputSchema"]["properties"]["action"]["enum"],
            json!(["bash", "python", "read", "type", "destroy"])
        );
        assert_eq!(current[0]["annotations"]["readOnlyHint"], false);
        assert_eq!(current[0]["annotations"]["destructiveHint"], true);
        let before = serde_json::to_vec(&old).unwrap().len();
        let after = serde_json::to_vec(&current).unwrap().len();
        println!(
            "discovery bytes: before={before}, after={after}, reduction={:.2}%",
            100.0 * (1.0 - after as f64 / before as f64)
        );
        assert!(after < before, "{after} vs {before}");
        assert!(crate::webterm_cmd::INSTRUCTIONS.len() < 600);
    }
    #[test]
    fn listing_is_paginated_and_does_not_repeat_terminal_metadata() {
        let t = TempDir::new().unwrap();
        let c = config(&t);
        for name in ["a", "b", "c"] {
            execute_cmd(&c, &format!("ensure {}", t.path().join(name).display())).unwrap();
        }
        let first = execute_cmd(&c, "ls --limit 2").unwrap();
        assert_eq!(first["total"], 3);
        assert_eq!(first["workspaces"].as_array().unwrap().len(), 2);
        assert_eq!(first["next_offset"], 2);
        let last = execute_cmd(&c, "ls --limit 2 --offset 2").unwrap();
        assert_eq!(last["workspaces"].as_array().unwrap().len(), 1);
        assert!(last.get("next_offset").is_none());
        let outside = execute_cmd(&c, "ls --offset 999").unwrap();
        assert_eq!(outside["workspaces"], json!([]));
    }
    #[test]
    fn invalid_tracking_or_options_never_create_workspace() {
        let t = TempDir::new().unwrap();
        let c = config(&t);
        let path = t.path().join("not-created");
        for options in [
            "--task test --summary '101/100 Invalid progress'",
            "--unknown yes",
            "--cols 0",
        ] {
            assert!(execute_cmd(&c, &format!("new {} {options}", path.display())).is_err());
            assert!(!path.exists());
        }
    }
    #[test]
    fn help_requires_no_database_or_runtime() {
        let value = execute_cmd(&Config::default(), "help read").unwrap();
        assert_eq!(value["commands"].as_array().unwrap().len(), 1);
    }
    #[tokio::test]
    async fn compact_wire_validation_and_legacy_compatibility() {
        let t = TempDir::new().unwrap();
        let c = Arc::new(config(&t));
        let _params = json!({"name":"webterm","arguments":{"cmd":"help write"}});
        let r = compact_tool_success(execute_cmd(&c, "help write").unwrap(), 1000);
        assert_eq!(r["isError"], false);
        assert_eq!(r["content"], json!([]));
        assert!(r["structuredContent"]["commands"].is_array());
        let output = compact_tool_success(
            json!({"output":"literal\n界", "terminal_id":17, "exit_code":0}),
            1000,
        );
        assert_eq!(output["content"], json!([]));
        assert_eq!(output["structuredContent"]["text"], "literal\n界");
        assert!(output["structuredContent"].get("output").is_none());
        assert_eq!(output["structuredContent"]["terminal_id"], 17);
        for args in [
            json!({}),
            json!({"cmd":1}),
            json!({"cmd":"help","workspace_id":"/tmp"}),
        ] {
            let p = json!({"name":"webterm","arguments":args});
            let r = call_tool(c.clone(), p.as_object()).await.unwrap();
            assert_eq!(r["isError"], true);
        }
        let p = json!({"name":"workspace_list","arguments":{}});
        assert_eq!(call_tool(c, p.as_object()).await.unwrap()["isError"], false);
    }
}

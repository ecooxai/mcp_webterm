// Included in web.rs: reuse the existing browser session and bearer authorization.
#[derive(Deserialize)]
struct ExplorerQuery {
    workspace_id: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    offset: usize,
}
fn explorer_authorized(state: &AppState, headers: &HeaderMap) -> bool {
    current_session(state, headers).is_some() || bearer_authorized(state, headers)
}
async fn explorer_js() -> Response {
    html_response(
        include_str!("../web/explorer.js"),
        "text/javascript; charset=utf-8",
    )
}
async fn terminal_links_js() -> Response {
    html_response(
        include_str!("../web/terminal-links.js"),
        "text/javascript; charset=utf-8",
    )
}
async fn terminal_text_js() -> Response {
    html_response(
        include_str!("../web/terminal-text.js"),
        "text/javascript; charset=utf-8",
    )
}
async fn explorer_css() -> Response {
    html_response(
        include_str!("../web/explorer.css"),
        "text/css; charset=utf-8",
    )
}
async fn logs_js() -> Response {
    html_response(
        include_str!("../web/tool-log.js"),
        "text/javascript; charset=utf-8",
    )
}
async fn model_viewer_js() -> Response {
    html_response(
        include_str!("../web/vendor/model-viewer.min.js"),
        "text/javascript; charset=utf-8",
    )
}
async fn explorer_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ExplorerQuery>,
) -> Response {
    if !explorer_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let config = state.config.clone();
    let mut r = api_task(
        move || crate::workspace_files::listing(&config, &q.workspace_id, &q.path, q.offset),
        StatusCode::OK,
    )
    .await;
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}
async fn explorer_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ExplorerQuery>,
) -> Response {
    if !explorer_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let config = state.config.clone();
    let mut r = api_task(
        move || crate::workspace_files::preview(&config, &q.workspace_id, &q.path),
        StatusCode::OK,
    )
    .await;
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}
#[derive(Deserialize)]
struct ResolveQuery {
    workspace_id: String,
    #[serde(default)]
    terminal_id: Option<i64>,
    text: String,
}
async fn explorer_resolve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ResolveQuery>,
) -> Response {
    if !explorer_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let config = state.config.clone();
    let mut r = api_task(
        move || {
            // Relative paths printed by a program are relative to its cwd, not the workspace.
            let cwd = q.terminal_id.and_then(|id| {
                let terminal = Database::open_config(&config).ok()?.terminal_by_id(id).ok()?;
                if terminal.backend() != "native-pty" {
                    return None;
                }
                let info = TerminalManager::new(&config).ok()?.native().info(&terminal.tmux_session).ok()?;
                crate::workspace_files::foreground_cwd(info.pid?)
            });
            crate::workspace_files::resolve(&config, &q.workspace_id, cwd.as_deref(), &q.text)
        },
        StatusCode::OK,
    )
    .await;
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}
#[derive(Deserialize)]
struct ToolsQuery {
    workspace_id: String,
    #[serde(default)]
    path: String,
}
fn no_store(mut r: Response) -> Response {
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}
async fn workspace_activity(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ToolsQuery>,
) -> Response {
    if !explorer_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let config = state.config.clone();
    let monitor = state.processes.clone();
    let self_port = state.config.listen.port();
    no_store(
        api_task(
            move || {
                let db = Database::open_config(&config)?;
                let workspace = db.workspace(&q.workspace_id)?;
                let manager = TerminalManager::new(&config)?;
                let shells = db
                    .list_terminals(Some(workspace.id))?
                    .into_iter()
                    .filter(|t| t.backend() == "native-pty")
                    .filter_map(|t| {
                        let pid = manager.native().info(&t.tmux_session).ok()?.pid?;
                        Some((t.id, t.name, pid))
                    })
                    .collect::<Vec<_>>();
                let sample = monitor.snapshot()?;
                let rows = sample["data"]["processes"].as_array().cloned().unwrap_or_default();
                crate::workspace_tools::activity(&config, &workspace.id.to_string(), &shells, &rows, self_port)
            },
            StatusCode::OK,
        )
        .await,
    )
}
async fn workspace_git_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ToolsQuery>,
) -> Response {
    if !explorer_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let config = state.config.clone();
    no_store(
        api_task(
            move || crate::workspace_tools::git_status(&config, &q.workspace_id),
            StatusCode::OK,
        )
        .await,
    )
}
async fn workspace_git_diff(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ToolsQuery>,
) -> Response {
    if !explorer_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let config = state.config.clone();
    no_store(
        api_task(
            move || crate::workspace_tools::git_diff(&config, &q.workspace_id, &q.path),
            StatusCode::OK,
        )
        .await,
    )
}
async fn workspace_tools_js() -> Response {
    html_response(
        include_str!("../web/workspace-tools.js"),
        "text/javascript; charset=utf-8",
    )
}
async fn explorer_raw(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((workspace, path)): Path<(String, String)>,
) -> Response {
    if !explorer_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let config = state.config.clone();
    let opened = tokio::task::spawn_blocking(move || {
        crate::workspace_files::open(&config, &workspace, &path)
    })
    .await;
    let (file, canonical, _) = match opened {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return api_error(e),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    // Static workspace documents cannot run scripts, navigate the parent, submit forms, or make network API calls.
    send_file(file, &canonical, &headers, "sandbox allow-same-origin; default-src 'none'; script-src 'none'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; font-src 'self' data:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'self'").await
}
#[derive(Deserialize)]
struct SiteRequest {
    workspace_id: String,
    path: String,
}
/// Issues a URL from which a browser can load one file and its neighbours without
/// a session header: pages in a sandboxed frame have no origin and cannot send one.
async fn explorer_site(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<SiteRequest>,
) -> Response {
    if let Some(response) = mutation_rejection(&state, &headers) {
        return response;
    }
    let config = state.config.clone();
    let opened = tokio::task::spawn_blocking(move || {
        crate::workspace_files::open(&config, &request.workspace_id, &request.path)
    })
    .await;
    let canonical = match opened {
        Ok(Ok((_, canonical, _))) => canonical,
        Ok(Err(e)) => return api_error(e),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let (Some(folder), Some(name)) = (canonical.parent(), canonical.file_name()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some((id, _, _)) = current_session(&state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let mut sessions = lock(&state.browser_auth.sessions);
    let Some(session) = sessions.get_mut(&id) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let known = session.sites.iter().find(|(_, path)| *path == folder).map(|(ticket, _)| ticket.clone());
    let ticket = known.unwrap_or_else(|| {
        if session.sites.len() >= 256 {
            session.sites.clear();
        }
        let ticket = uuid::Uuid::new_v4().simple().to_string();
        session.sites.insert(ticket.clone(), folder.to_path_buf());
        ticket
    });
    drop(sessions);
    let name: String = name.to_string_lossy().bytes().map(|b| match b {
        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect();
    no_store(Json(serde_json::json!({"url": format!("/api/v1/files/site/{ticket}/{name}")})).into_response())
}
async fn explorer_site_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ticket, path)): Path<(String, String)>,
) -> Response {
    let now = Instant::now();
    let folder = lock(&state.browser_auth.sessions)
        .values()
        .filter(|session| session.expires_at > now)
        .find_map(|session| session.sites.get(&ticket).cloned());
    let Some(folder) = folder else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let root = folder.clone();
    let opened = tokio::task::spawn_blocking(move || crate::workspace_files::open_in_root(root, &path)).await;
    let Ok(Ok((file, canonical, _))) = opened else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Page scripts can read what they load, so keep .env, .git, .ssh and the like out of reach.
    let hidden = canonical.strip_prefix(&folder).map_or(true, |relative| {
        relative.components().any(|part| part.as_os_str().to_string_lossy().starts_with('.'))
    });
    if hidden {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Without allow-same-origin the page cannot reach WebTerm's storage or API, even in its own tab.
    let mut response = send_file(file, &canonical, &headers, "sandbox allow-scripts allow-forms allow-modals allow-popups allow-downloads allow-pointer-lock allow-presentation; frame-ancestors 'self'").await;
    // The page has an opaque origin: its modules, fonts and fetches need CORS.
    response.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    response
}
async fn send_file(file: std::fs::File, canonical: &std::path::Path, headers: &HeaderMap, policy: &'static str) -> Response {
    let length = match file.metadata() {
        Ok(m) if m.is_file() => m.len(),
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    let range = match crate::workspace_files::byte_range(
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
        length,
    ) {
        Ok(v) => v,
        Err(_) => {
            let mut r = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            r.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{length}")).unwrap(),
            );
            return r;
        }
    };
    let (start, count) = range.map(|(s, e)| (s, e - s + 1)).unwrap_or((0, length));
    let mut file = tokio::fs::File::from_std(file);
    if tokio::io::AsyncSeekExt::seek(&mut file, std::io::SeekFrom::Start(start))
        .await
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let stream = tokio_util::io::ReaderStream::with_capacity(
        tokio::io::AsyncReadExt::take(file, count),
        64 * 1024,
    );
    let mut response = Body::from_stream(stream).into_response();
    *response.status_mut() = if range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let (_, mime) = crate::workspace_files::kind(canonical);
    let h = response.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    h.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&count.to_string()).unwrap(),
    );
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    h.insert("content-security-policy", HeaderValue::from_static(policy));
    if let Some((s, e)) = range {
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {s}-{e}/{length}")).unwrap(),
        );
    }
    response
}
async fn browser_tool_logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<crate::audit::Query>,
) -> Response {
    if !explorer_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let c = state.config.clone();
    let mut r = api_task(move || crate::audit::page(&c, &q), StatusCode::OK).await;
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}
async fn browser_tool_log_detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if !explorer_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let c = state.config.clone();
    let mut r = api_task(move || crate::audit::detail(&c, id), StatusCode::OK).await;
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}
#[cfg(test)]
mod explorer_route_tests {
    use super::*;
    use tower::ServiceExt;
    #[tokio::test]
    async fn private_endpoints_require_auth() {
        for url in [
            "/api/v1/files/list?workspace_id=1",
            "/api/v1/files/preview?workspace_id=1&path=a",
            "/api/v1/files/raw/1/a",
            "/api/v1/files/resolve?workspace_id=1&text=a",
            "/api/v1/tool-logs",
            "/api/v1/tool-logs/1",
        ] {
            let app = router_with_auth(Config::default(), None, Duration::from_secs(600));
            let r = app
                .oneshot(Request::builder().uri(url).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{url}");
        }
    }
}

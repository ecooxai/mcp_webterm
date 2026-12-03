async fn browser_replay_tasks(State(state): State<AppState>, headers: HeaderMap) -> Response {
    replay_response(state, headers, |config| {
        Ok(Json(crate::audit::replay_tasks(config)?).into_response())
    })
    .await
}

async fn browser_replay_task(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    replay_response(state, headers, move |config| {
        Ok(match crate::audit::replay_task(config, &id)? {
            Some(task) => Json(task).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        })
    })
    .await
}

async fn browser_replay_frame(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, index)): Path<(i64, i64)>,
) -> Response {
    replay_response(state, headers, move |config| {
        Ok(match crate::audit::replay_frame(config, id, index)? {
            Some((mime, data)) => (
                [
                    (header::CONTENT_TYPE, mime),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                ],
                data,
            )
                .into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        })
    })
    .await
}

async fn replay_response(
    state: AppState,
    headers: HeaderMap,
    endpoint: impl FnOnce(&Config) -> Result<Response> + Send + 'static,
) -> Response {
    let mut response = if explorer_authorized(&state, &headers) {
        match tokio::task::spawn_blocking(move || endpoint(&state.config)).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                tracing::warn!(%error, "computer replay request failed");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
            Err(error) => {
                tracing::error!(%error, "computer replay task failed");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    };
    response.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

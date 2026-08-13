//! 仪表盘静态托管：Rust 直接 serve `frontend/dist/`（Vite 构建产物）下的文件。
//! 仅限该目录内，禁止 `..` 路径穿越。

use std::path::Path;

use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Serialize;

use crate::{store::AppState, error::ApiError};

#[derive(Serialize)]
struct HealthStatus {
    status: &'static str,
    video_count: usize,
}

async fn index(State(state): State<AppState>) -> Response {
    serve_file(&state.config.frontend_dir, Path::new("index.html")).await
}

async fn health(
    State(state): State<AppState>,
) -> Result<Json<HealthStatus>, ApiError> {
    let stats = state.stats().await?;
    Ok(Json(HealthStatus {
        status: "ok",
        video_count: stats.total_videos,
    }))
}

/// 托管 `frontend/dist/` 下的静态资源（css/js/图标等）。
/// 请求路径 `/assets/{rest}` 映射到构建产物的 `assets/{rest}`（Vite 输出约定）。
async fn asset(
    State(state): State<AppState>,
    AxumPath(rest): AxumPath<String>,
) -> Response {
    serve_file(&state.config.frontend_dir, &Path::new("assets").join(&rest)).await
}

async fn serve_file(frontend_dir: &Path, rel: &Path) -> Response {
    // 防穿越：把请求路径规整后必须仍位于 frontend_dir 内。
    let candidate = frontend_dir.join(rel);
    let Ok(candidate) = candidate.canonicalize() else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let Ok(root) = frontend_dir.canonicalize() else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    if !candidate.starts_with(&root) {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    if !candidate.is_file() {
        // 容错：请求非文件时回退到 index.html（SPA 友好）。
        let index = root.join("index.html");
        if index.is_file() {
            return read_and_respond(&index).await;
        }
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    read_and_respond(&candidate).await
}

async fn read_and_respond(path: &Path) -> Response {
    match tokio::fs::read(path).await {
        Ok(bytes) => {
            let mime = mime_guess::from_path(path)
                .first_or_octet_stream()
                .to_string();
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, mime)],
                bytes,
            )
                .into_response()
        }
        Err(_) => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// 组装 Router 时由 api::router 调用，把静态路由挂在最外层（不受 /api 鉴权影响）。
pub(crate) fn static_router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/", get(index))
        .route("/health", get(health))
        .route("/assets/{*rest}", get(asset))
}

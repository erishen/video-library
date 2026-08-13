use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::Response,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::{
    AppState, Config,
    error::ApiError,
    file_token::{make_token, verify_token},
    model::{
        CleanupResult, DecideKeepRequest, DeleteScanResult, DuplicatePage, RootsResponse,
        ScanPage, ScanQuery, ScanStatus, ScanTask, Stats, TranscodeStatus, UpdateVideoRequest,
        Video, VideoPage, VideoQuery,
    },
    static_files,
};

/// 列出可用挂载盘，供前端「选择磁盘」下拉使用（macOS 读 /Volumes，Linux 读 /mnt、/media、/run/media）。
fn list_volumes() -> Vec<VolumeInfo> {
    let mut vols: Vec<VolumeInfo> = Vec::new();
    for dir in ["/Volumes", "/mnt", "/media", "/run/media"] {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if name.is_empty() || name.starts_with('.') {
                    continue;
                }
                vols.push(VolumeInfo {
                    path: path.to_string_lossy().to_string(),
                    label: name,
                });
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !vols.iter().any(|v| v.path == home) {
            vols.push(VolumeInfo {
                path: home,
                label: "Home".to_string(),
            });
        }
    }
    vols
}

#[derive(Serialize)]
struct VolumeInfo {
    path: String,
    label: String,
}

/// 按文件夹名在「非本库的挂载盘」里定位真实绝对路径。
/// 浏览器选文件夹只给相对名（如 `2025`/`DCIM`），拿不到移动硬盘挂载点；
/// 这里在服务端按卷枚举，做深度受限的目录名匹配（最多 3 层）。
/// 仅当唯一命中时返回；命中多个或零个都返回 None（交由前端退回手动填路径）。
fn resolve_folder_name(name: &str, library_root: &std::path::Path) -> Option<std::path::PathBuf> {
    if name.is_empty() {
        return None;
    }
    // 1) 本库子目录优先：选中的若是 LIBRARY_ROOT 内的子目录，直接解析出它的绝对路径，
    //    前端拿到后交给 start_scan 即扫描该目录本身，「相对拼到 LIBRARY_ROOT 下」不再发生。
    if let Ok(found) = find_unique_dir(&[library_root.to_path_buf()], name) {
        return Some(found);
    }
    // 2) 卷反查：排除包含本库的卷（如 Home），避免把本库子目录误当成外接盘命中。
    let vol_roots: Vec<std::path::PathBuf> = list_volumes()
        .into_iter()
        .map(|v| std::path::PathBuf::from(v.path))
        .filter(|v| !library_root.starts_with(v))
        .collect();
    find_unique_dir(&vol_roots, name).ok()
}

/// 在 `roots` 下按目录名做深度受限（3 层）查找。
/// 按 canonicalize 后的真实路径去重（macOS 下同一物理目录常有多个入口，
/// 如 /Users 与 /Volumes/Macintosh HD/Users，去重后才判断是否唯一）。
/// 唯一命中返回 `Ok(绝对路径)`；零个或多个返回 `Err(命中数)`。
fn find_unique_dir(
    roots: &[std::path::PathBuf],
    name: &str,
) -> Result<std::path::PathBuf, usize> {
    let mut found: Option<std::path::PathBuf> = None;
    let mut count = 0usize;
    let mut seen = std::collections::HashSet::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        for entry in WalkDir::new(root)
            .max_depth(3)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_dir() || entry.file_name().to_string_lossy() != name {
                continue;
            }
            let canonical = entry
                .path()
                .canonicalize()
                .unwrap_or_else(|_| entry.path().to_path_buf());
            if !seen.insert(canonical.clone()) {
                continue; // 同一物理目录的另一个入口
            }
            count += 1;
            if count > 1 {
                return Err(count);
            }
            found = Some(canonical);
        }
    }
    match found {
        Some(path) => Ok(path), // count == 1
        None => Err(0),
    }
}

#[derive(Debug, Deserialize)]
struct ResolveScanFolderBody {
    name: String,
    /// 可选：优先在该目录内按名字定位。前端把当前已填的路径传上来，
    /// 覆盖「磁盘下拉选完挂载点后，再在选子目录里选其子目录」的场景。
    base: Option<String>,
}

#[derive(Serialize)]
struct ResolveScanFolderResult {
    path: Option<String>,
}

/// 前端「选择子目录」只能拿到文件夹的叶子名，用它去反查真实绝对路径。
/// 若用户已选定 `base`（磁盘下拉或已填路径），**只在该 base 内定位**——base 是明确意图，
/// 回退到全局搜索可能把同名目录解析到别的盘上；仅当 base 为空时才在本库 / 挂载盘里搜索。
async fn resolve_scan_folder(
    State(state): State<AppState>,
    Json(body): Json<ResolveScanFolderBody>,
) -> Result<Json<ResolveScanFolderResult>, ApiError> {
    let name = body.name.clone();
    let lib = state.config.library_root.clone();
    let base = body.base.clone();
    let path = tokio::task::spawn_blocking(move || {
        if let Some(base) = base {
            if !base.is_empty() {
                return find_unique_dir(&[std::path::PathBuf::from(base)], &name).ok();
            }
        }
        resolve_folder_name(&name, &lib)
    })
    .await
    .map_err(|e| ApiError::internal(format!("resolve failed: {e}")))?;
    Ok(Json(ResolveScanFolderResult {
        path: path.map(|p| p.to_string_lossy().to_string()),
    }))
}

#[derive(Debug, Deserialize)]
struct StartScanBody {
    /// 可选：要扫描的目录。绝对路径可直接扫描任意目录；相对路径则相对 `LIBRARY_ROOT`；
    /// 缺省扫描整个 `LIBRARY_ROOT`。
    #[serde(alias = "root")]
    file: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct FileQuery {
    token: Option<String>,
}

pub fn router(state: AppState) -> Router {
    let protected = Router::<AppState>::new()
        .route("/videos", get(list_videos))
        .route(
            "/videos/{id}",
            get(get_video).patch(update_video).delete(delete_video),
        )
        .route("/scan", get(list_scans).post(start_scan))
        .route("/scan/resolve", post(resolve_scan_folder))
        .route("/scan/{id}", get(scan_status).delete(delete_scan))
        .route("/scan/{id}/cancel", post(cancel_scan))
        .route("/stats", get(stats))
        .route("/roots", get(list_roots))
        .route("/volumes", get(volumes))
        .route("/videos/{id}/transcode", get(transcode_status).post(transcode_start))
        .route("/duplicates", get(duplicates))
        .route("/duplicates/{hash}/keep", post(duplicate_keep))
        .route("/duplicates/{hash}/dismiss", post(duplicate_dismiss))
        .route("/cleanup/decisions", post(cleanup_decisions))
        .route("/cleanup/all", post(cleanup_all))
        .route("/cleanup/clear", post(cleanup_clear))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::middleware::api_key_guard,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::middleware::rate_limit,
        ));

    // 视频原文件：字节流，支持 HTTP Range（浏览器拖动进度）。鉴权仅在配置了 API_KEY 时校验签名 token。
    let content = Router::<AppState>::new()
        .route("/videos/{id}/file", get(video_file))
        .route("/videos/{id}/transcode/file", get(transcode_file))
        .route("/videos/{id}/thumb", get(video_thumb))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::middleware::rate_limit_file,
        ));

    let api = protected.merge(content);

    static_files::static_router()
        .nest("/api", api)
        .with_state(state)
}

fn file_url_for(id: u64, config: &Config) -> String {
    if config.api_key.is_some() {
        format!(
            "/api/videos/{}/file?token={}",
            id,
            make_token(id, &config.file_token_secret)
        )
    } else {
        format!("/api/videos/{}/file", id)
    }
}

fn transcode_file_url_for(id: u64, config: &Config) -> String {
    if config.api_key.is_some() {
        format!(
            "/api/videos/{}/transcode/file?token={}",
            id,
            make_token(id, &config.file_token_secret)
        )
    } else {
        format!("/api/videos/{}/transcode/file", id)
    }
}

fn thumb_url_for(id: u64, config: &Config) -> String {
    if config.api_key.is_some() {
        format!(
            "/api/videos/{}/thumb?token={}",
            id,
            make_token(id, &config.file_token_secret)
        )
    } else {
        format!("/api/videos/{}/thumb", id)
    }
}

/// 返回视频缩略图（按需用 ffmpeg 抽一帧并缓存，`<video_id>.jpg`）。鉴权与 `/file` 一致。
async fn video_thumb(
    State(state): State<AppState>,
    Path(id): Path<u64>,
    Query(query): Query<FileQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    if state.config.api_key.is_some() {
        let token = query.token.as_deref().unwrap_or("");
        if !verify_token(id, token, &state.config.file_token_secret) {
            return Err(ApiError::unauthorized("missing or invalid file token"));
        }
    }
    let path = state.ensure_thumb(id).await?;
    serve_path_file(&path, &headers).await
}

/// 查询转码状态；`done` 时附带转码产物 URL。
async fn transcode_status(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<Json<TranscodeStatus>, ApiError> {
    let mut status = state.transcode_status(id).await?;
    if status.status == "done" {
        status.file_url = Some(transcode_file_url_for(id, &state.config));
    }
    Ok(Json(status))
}

/// 启动按需转码（幂等），返回当前状态。
async fn transcode_start(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<Json<TranscodeStatus>, ApiError> {
    let mut status = state.start_transcode(id).await?;
    if status.status == "done" {
        status.file_url = Some(transcode_file_url_for(id, &state.config));
    }
    Ok(Json(status))
}

/// 以原始字节返回转码产物（MP4），支持 HTTP Range。鉴权与 `/file` 一致。
async fn transcode_file(
    State(state): State<AppState>,
    Path(id): Path<u64>,
    Query(query): Query<FileQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    if state.config.api_key.is_some() {
        let token = query.token.as_deref().unwrap_or("");
        if !verify_token(id, token, &state.config.file_token_secret) {
            return Err(ApiError::unauthorized("missing or invalid file token"));
        }
    }
    let path = state.transcode_path(id);
    if !path.exists() {
        return Err(ApiError::not_found("transcoded file not ready"));
    }
    serve_path_file(&path, &headers).await
}

async fn list_videos(
    State(state): State<AppState>,
    Query(query): Query<VideoQuery>,
) -> Result<Json<VideoPage>, ApiError> {
    let mut page = state.list_videos(query).await?;
    for video in &mut page.items {
        video.file_url = file_url_for(video.id, &state.config);
        video.thumb_url = Some(thumb_url_for(video.id, &state.config));
    }
    Ok(Json(page))
}

async fn list_roots(
    State(state): State<AppState>,
) -> Result<Json<RootsResponse>, ApiError> {
    let response = state.list_roots().await?;
    Ok(Json(response))
}

async fn get_video(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<Json<Video>, ApiError> {
    let mut video = state.get_video(id).await?;
    video.file_url = file_url_for(video.id, &state.config);
    video.thumb_url = Some(thumb_url_for(video.id, &state.config));
    Ok(Json(video))
}

async fn update_video(
    State(state): State<AppState>,
    Path(id): Path<u64>,
    Json(request): Json<UpdateVideoRequest>,
) -> Result<Json<Video>, ApiError> {
    let mut video = state.update_video(id, request).await?;
    video.file_url = file_url_for(video.id, &state.config);
    video.thumb_url = Some(thumb_url_for(video.id, &state.config));
    Ok(Json(video))
}

async fn delete_video(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<StatusCode, ApiError> {
    state.delete_video(id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn start_scan(
    State(state): State<AppState>,
    Json(body): Json<StartScanBody>,
) -> Result<(StatusCode, Json<ScanTask>), ApiError> {
    let input_is_abs = body
        .file
        .as_ref()
        .map(|f| std::path::Path::new(f).is_absolute())
        .unwrap_or(false);
    let root = match body.file {
        Some(file) if std::path::Path::new(&file).is_absolute() => std::path::PathBuf::from(file),
        Some(rel) => {
            let joined = state.config.library_root.join(&rel);
            // 相对路径先拼到 LIBRARY_ROOT 之下；若不存在，说明该名称指向的是本库之外的目录
            // （如选中的外接盘/Home 子目录），按名字反查真实绝对路径，无需用户手动拼接。
            if joined.exists() {
                joined
            } else if let Some(resolved) = resolve_folder_name(&rel, &state.config.library_root) {
                resolved
            } else {
                joined
            }
        }
        None => state.config.library_root.clone(),
    };
    if !root.exists() {
        let hint = if input_is_abs {
            " 请确认该绝对路径存在且可访问。"
        } else {
            " 相对路径会拼到 LIBRARY_ROOT 之下；若目标在外接盘，请改用绝对路径。"
        };
        return Err(ApiError::bad_request(format!(
            "root not found: {}{}",
            root.display(),
            hint
        )));
    }
    let task = state.start_scan(root).await?;
    Ok((StatusCode::ACCEPTED, Json(task)))
}

async fn list_scans(
    State(state): State<AppState>,
    Query(query): Query<ScanQuery>,
) -> Result<Json<ScanPage>, ApiError> {
    Ok(Json(state.list_scans(query).await?))
}

async fn scan_status(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<Json<ScanTask>, ApiError> {
    let task = state
        .store
        .get_scan(id)
        .await?
        .ok_or_else(|| ApiError::not_found("scan task not found"))?;
    Ok(Json(task))
}

async fn cancel_scan(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<Json<ScanStatus>, ApiError> {
    let status = state.cancel_scan(id).await?;
    Ok(Json(status))
}

async fn delete_scan(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<Json<DeleteScanResult>, ApiError> {
    Ok(Json(state.delete_scan(id).await?))
}

async fn stats(State(state): State<AppState>) -> Result<Json<Stats>, ApiError> {
    Ok(Json(state.stats().await?))
}

async fn volumes() -> Json<Vec<VolumeInfo>> {
    Json(list_volumes())
}

async fn duplicates(State(state): State<AppState>) -> Result<Json<DuplicatePage>, ApiError> {
    let mut page = state.duplicates().await?;
    for group in &mut page.items {
        for item in &mut group.items {
            item.file_url = file_url_for(item.id, &state.config);
            item.thumb_url = Some(thumb_url_for(item.id, &state.config));
        }
    }
    Ok(Json(page))
}

async fn duplicate_keep(
    State(state): State<AppState>,
    Path(hash): Path<String>,
    Json(request): Json<DecideKeepRequest>,
) -> Result<Json<CleanupResult>, ApiError> {
    let affected = state.decide_duplicate(&hash, Some(request.keep_id)).await?;
    Ok(Json(affected))
}

async fn duplicate_dismiss(
    State(state): State<AppState>,
    Path(hash): Path<String>,
) -> Result<Json<CleanupResult>, ApiError> {
    let affected = state.decide_duplicate(&hash, None).await?;
    Ok(Json(affected))
}

async fn cleanup_decisions(
    State(state): State<AppState>,
) -> Result<Json<CleanupResult>, ApiError> {
    Ok(Json(state.apply_decisions().await?))
}

async fn cleanup_all(State(state): State<AppState>) -> Result<Json<CleanupResult>, ApiError> {
    Ok(Json(state.apply_decisions().await?))
}

async fn cleanup_clear(State(state): State<AppState>) -> Result<Json<CleanupResult>, ApiError> {
    Ok(Json(state.clear_decisions().await?))
}

/// 以原始字节返回视频文件，支持 HTTP Range（浏览器拖动进度用）。
/// 配置了 `API_KEY` 时先校验签名 token（fail-closed）。
async fn video_file(
    State(state): State<AppState>,
    Path(id): Path<u64>,
    Query(query): Query<FileQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    if state.config.api_key.is_some() {
        let token = query.token.as_deref().unwrap_or("");
        if !verify_token(id, token, &state.config.file_token_secret) {
            return Err(ApiError::unauthorized("missing or invalid file token"));
        }
    }
    let path = state
        .video_path(id)
        .await?
        .ok_or_else(|| ApiError::not_found("video file not found"))?;
    if !path.exists() {
        // 源文件不可用时给出可操作提示：多半是外接盘没插/没挂载。
        let base = state
            .get_video(id)
            .await
            .map(|v| v.base_path)
            .unwrap_or_default();
        let base_gone = !base.is_empty() && !std::path::Path::new(&base).exists();
        return Err(ApiError::not_found(if base_gone {
            format!("视频源文件不可访问：所在目录「{base}」不存在或磁盘未连接，请插上外接盘后再试")
        } else {
            "视频源文件缺失（视频文件可能已被移动/删除）".to_owned()
        }));
    }
    serve_path_file(&path, &headers).await
}

/// 按字节返回磁盘文件，支持单段 HTTP Range（浏览器拖动进度用）。
async fn serve_path_file(
    path: &std::path::Path,
    headers: &axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let mime = mime_guess::from_path(path)
        .first_or_octet_stream()
        .to_string();
    let size = std::fs::metadata(path)
        .map_err(|e| ApiError::internal(format!("metadata: {e}")))?
        .len();

    // 解析 Range 头（仅支持单段 bytes=start-end）。
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_range);
    let (start, end) = match range {
        Some((s, e)) if s < size => (s, e.min(size - 1)),
        _ => (0, size.saturating_sub(1)),
    };

    if start > 0 || end < size - 1 {
        // 206 部分内容。
        let owned = path.to_path_buf();
        let chunk = tokio::task::spawn_blocking(move || read_range(&owned, start, end))
            .await
            .map_err(|e| ApiError::internal(format!("read failed: {e}")))?
            .map_err(|e| ApiError::internal(format!("read failed: {e}")))?;
        let content_length = (end - start + 1) as u64;
        let body = axum::body::Body::from(chunk);
        let response = Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, mime)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{size}"),
            )
            .header(header::CONTENT_LENGTH, content_length)
            .body(body)
            .map_err(|e| ApiError::internal(format!("build response: {e}")))?;
        Ok(response)
    } else {
        // 200 全量：流式返回，避免大文件整读进内存。
        let file = tokio::fs::File::open(&path)
            .await
            .map_err(|e| ApiError::internal(format!("open: {e}")))?;
        let stream = tokio_util::io::ReaderStream::new(file);
        let body = axum::body::Body::from_stream(stream);
        let response = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, size)
            .body(body)
            .map_err(|e| ApiError::internal(format!("build response: {e}")))?;
        Ok(response)
    }
}

fn parse_range(value: &str) -> Option<(u64, u64)> {
    let value = value.trim();
    let rest = value.strip_prefix("bytes=")?;
    let (start, end) = rest.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = if end.trim().is_empty() {
        u64::MAX // 末尾不指定：读到文件结束
    } else {
        end.trim().parse().ok()?
    };
    Some((start, end))
}

/// 读取 [start, end] 区间字节（含端点）。
fn read_range(path: &std::path::Path, start: u64, end: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let len = (end - start + 1) as usize;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

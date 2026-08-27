use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use governor::{Quota, RateLimiter};
use rusqlite::OptionalExtension;
use tokio::sync::{Mutex, Semaphore};
use tokio_rusqlite::Connection;
use walkdir::WalkDir;

use crate::{
    config::{Config, HashMode},
    error::{ApiError, BackendError},
    middleware::KeyedLimiter,
    model::{
        CleanupResult, DeleteScanResult, Disposition, DuplicateGroup, DuplicateItem, DuplicatePage,
        KeyStat, NewVideo, ResolutionBuckets, RootEntry, RootsResponse, ScanPage, ScanQuery,
        ScanStatus, ScanTask, SizeBuckets, Stats, TranscodeStatus, UpdateVideoRequest, Video,
        VideoPage, VideoQuery,
    },
    video_meta::{file_mtime, hash_file, probe_video},
};

const DEFAULT_PAGE_SIZE: usize = 50;
const MAX_PAGE_SIZE: usize = 500;
/// 每批并发探测数（来自配置 `SCAN_CONCURRENCY`）。
fn scan_chunk() -> usize {
    std::env::var("SCAN_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4)
}

const SCHEMA_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA busy_timeout = 5000;

CREATE TABLE IF NOT EXISTS videos (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    base_path     TEXT    NOT NULL DEFAULT '',
    relative_path TEXT    NOT NULL UNIQUE,
    name          TEXT    NOT NULL,
    extension     TEXT    NOT NULL,
    size_bytes    INTEGER NOT NULL,
    mtime         INTEGER NOT NULL DEFAULT 0,
    content_hash  TEXT    NOT NULL,
    container     TEXT NOT NULL DEFAULT '',
    codec         TEXT NOT NULL DEFAULT '',
    width         INTEGER,
    height        INTEGER,
    duration_ms   INTEGER,
    bitrate       INTEGER,
    fps           REAL,
    audio_codec   TEXT NOT NULL DEFAULT '',
    audio_channels INTEGER,
    audio_sample_rate INTEGER,
    note          TEXT NOT NULL DEFAULT '',
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    disposition   TEXT NOT NULL DEFAULT 'undecided'
);
CREATE INDEX IF NOT EXISTS idx_videos_codec ON videos(codec);
CREATE INDEX IF NOT EXISTS idx_videos_hash ON videos(content_hash);
CREATE INDEX IF NOT EXISTS idx_videos_container ON videos(container);
CREATE INDEX IF NOT EXISTS idx_videos_disposition ON videos(disposition);

CREATE TABLE IF NOT EXISTS scan_tasks (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    root        TEXT    NOT NULL,
    status      TEXT    NOT NULL,
    total_files INTEGER NOT NULL DEFAULT 0,
    processed   INTEGER NOT NULL DEFAULT 0,
    added       INTEGER NOT NULL DEFAULT 0,
    duplicates  INTEGER NOT NULL DEFAULT 0,
    failed      INTEGER NOT NULL DEFAULT 0,
    error       TEXT,
    started_at  INTEGER NOT NULL,
    finished_at INTEGER
);

CREATE TABLE IF NOT EXISTS transcode_tasks (
    video_id    INTEGER PRIMARY KEY,
    status      TEXT    NOT NULL,
    error       TEXT,
    started_at  INTEGER NOT NULL,
    finished_at INTEGER
);
"#;

/// 进程级共享状态：SQLite 存储 + 配置 + 限流器 + 进行中扫描的取消句柄。
#[derive(Clone)]
pub struct AppState {
    pub(crate) store: Arc<VideoStore>,
    pub(crate) config: Config,
    pub(crate) rate_limiter: Arc<KeyedLimiter>,
    /// scan_id -> 取消标记。worker 每处理一批文件检查一次。
    active_scans: Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>>,
    /// 全局并行转码数信号量（ffmpeg 是 CPU/IO 大户，限制同时运行的转码任务数）。
    transcode_permits: Arc<Semaphore>,
    /// 全局并行缩略图抽取数信号量（同样跑 ffmpeg，但一帧很快，容量可略大）。
    thumb_permits: Arc<Semaphore>,
}

impl AppState {
    pub async fn new(config: Config) -> Self {
        let store = Arc::new(
            VideoStore::open(&config.db_path)
                .await
                .expect("failed to open sqlite store"),
        );
        // 启动恢复：内存里的 active_scans 在重启后是空的，任何残留的 running/pending
        // 任务都不可能有活 worker 在处理，属于被孤儿化的死任务，直接标 cancelled，
        // 避免 UI 永远显示「扫描中」。用户需要时重新发起扫描即可。
        store.recover_orphaned_scans().await;
        if !config.library_root.exists() {
            // 库根（或外接盘）临时不可达不应拖垮整个服务：只记日志，扫描端点会再报具体错误。
            if let Err(err) = fs::create_dir_all(&config.library_root) {
                eprintln!(
                    "[warn] LIBRARY_ROOT 不可创建 {}: {err}",
                    config.library_root.display()
                );
            }
        }
        for dir in [&config.transcode_dir, &config.thumb_dir] {
            if let Err(err) = fs::create_dir_all(dir) {
                eprintln!("[warn] 数据目录不可创建 {}: {err}", dir.display());
            }
        }
        let quota = Quota::with_period(std::time::Duration::from_secs(1))
            .unwrap()
            .allow_burst(std::num::NonZeroU32::new(config.rate_limit_per_sec.max(1)).unwrap());
        let transcode_concurrency = config.transcode_concurrency;
        Self {
            store,
            config,
            rate_limiter: Arc::new(RateLimiter::keyed(quota)),
            active_scans: Arc::new(Mutex::new(HashMap::new())),
            transcode_permits: Arc::new(Semaphore::new(transcode_concurrency)),
            thumb_permits: Arc::new(Semaphore::new(4)),
        }
    }

    // ---------------- 扫描 ----------------

    pub(crate) async fn start_scan(&self, root: PathBuf) -> Result<ScanTask, ApiError> {
        let task = self.store.create_scan_task(&root).await?;
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_scans
            .lock()
            .await
            .insert(task.id, cancel.clone());
        let worker = self.clone();
        let root_clone = root.clone();
        tokio::spawn(async move {
            worker.scan_worker(task.id, cancel, root_clone).await;
        });
        Ok(task)
    }

    pub(crate) async fn cancel_scan(&self, id: u64) -> Result<ScanStatus, ApiError> {
        // 若有活 worker：置取消标志，worker 下一批检查时会切到 cancelled。
        if let Some(cancel) = self.active_scans.lock().await.get(&id).cloned() {
            cancel.store(true, Ordering::Relaxed);
        } else {
            // 孤儿任务（后端重启过 / worker 早已结束）：active_scans 里没有对应条目，
            // 仅靠 worker 翻转已不可能，直接把 DB 状态翻掉，让 UI 停止显示「扫描中」。
            self.store
                .finish_scan(id, ScanStatus::Cancelled, None)
                .await;
        }
        let task = self
            .store
            .get_scan(id)
            .await?
            .ok_or_else(|| ApiError::not_found("scan task not found"))?;
        Ok(task.status)
    }

    pub(crate) async fn delete_scan(&self, id: u64) -> Result<DeleteScanResult, ApiError> {
        let result = self.store.delete_scan(id).await?;
        self.active_scans.lock().await.remove(&id);
        Ok(result)
    }

    /// 启动恢复：把残留的 running/pending 扫描任务标为 cancelled。
    /// 进程重启后 active_scans 必然为空，这些任务不可能再有活 worker，属孤儿死任务。
    pub(crate) async fn recover_orphaned_scans(&self) {
        self.store.recover_orphaned_scans().await;
    }

    /// 转码产物路径：`<transcode_dir>/<video_id>.mp4`，幂等可复用。
    pub(crate) fn transcode_path(&self, id: u64) -> PathBuf {
        self.config.transcode_dir.join(format!("{id}.mp4"))
    }

    /// 缩略图路径：`<thumb_dir>/<video_id>.jpg`。
    pub(crate) fn thumb_path(&self, id: u64) -> PathBuf {
        self.config.thumb_dir.join(format!("{id}.jpg"))
    }

    /// 确保缩略图存在：已缓存直接返回，否则用 ffmpeg 抽一帧生成后返回。
    /// 源文件缺失时报可操作错误，不泛化。
    pub(crate) async fn ensure_thumb(&self, id: u64) -> Result<PathBuf, ApiError> {
        let out = self.thumb_path(id);
        if out.exists() {
            return Ok(out);
        }
        let src = self
            .store
            .video_path(id)
            .await?
            .ok_or_else(|| ApiError::not_found("video not found"))?;
        if !src.exists() {
            return Err(ApiError::not_found(
                "视频源文件不可访问（磁盘未连接或文件已被移动/删除）",
            ));
        }
        let permit = match self.thumb_permits.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => return Err(ApiError::internal("缩略图信号量关闭")),
        };
        let ffmpeg = self.config.transcode_ffmpeg.clone();
        let src_for_worker = src.clone();
        let out_for_worker = out.clone();
        let result = tokio::task::spawn_blocking(move || {
            run_ffmpeg_thumb(&ffmpeg, &src_for_worker, &out_for_worker)
        })
        .await;
        drop(permit);
        match result {
            Ok(Ok(())) => Ok(out),
            Ok(Err(message)) => Err(ApiError::internal(format!("生成缩略图失败：{message}"))),
            Err(join_error) => Err(ApiError::internal(format!(
                "生成缩略图失败：join: {join_error}"
            ))),
        }
    }

    /// 查询某个视频的转码状态。产物文件已存在时直接视为 `done`。
    pub(crate) async fn transcode_status(&self, id: u64) -> Result<TranscodeStatus, ApiError> {
        let out = self.transcode_path(id);
        if out.exists() {
            return Ok(TranscodeStatus {
                video_id: id,
                status: "done".to_owned(),
                error: None,
                file_url: None, // URL 由 API 层按签名 token 拼接
            });
        }
        let (status, error) = self
            .store
            .get_transcode(id)
            .await?
            .unwrap_or(("idle".to_owned(), None));
        Ok(TranscodeStatus {
            video_id: id,
            status,
            error,
            file_url: None,
        })
    }

    /// 启动（或复用进行中的）按需转码。产物已存在/任务运行中/已失败都幂等返回当前状态。
    pub(crate) async fn start_transcode(&self, id: u64) -> Result<TranscodeStatus, ApiError> {
        let out_path = self.transcode_path(id);
        if out_path.exists() {
            return self.transcode_status(id).await;
        }
        let src = self
            .store
            .video_path(id)
            .await?
            .ok_or_else(|| ApiError::not_found("video not found"))?;
        if !src.exists() {
            // 源文件不可用时给出可操作提示：多半是外接盘没插/没挂载。
            let base = self
                .store
                .get_video(id)
                .await?
                .map(|v| v.base_path)
                .unwrap_or_default();
            let base_gone = !base.is_empty() && !std::path::Path::new(&base).exists();
            return Err(ApiError::not_found(if base_gone {
                format!(
                    "视频源文件不可访问：所在目录「{base}」不存在或磁盘未连接，请插上外接盘后再试"
                )
            } else {
                "视频源文件缺失（视频文件可能已被移动/删除）".to_owned()
            }));
        }
        self.spawn_transcode(id, Some(src)).await?;
        self.transcode_status(id).await
    }

    /// 幂等入队一个转码任务：产物已存在/运行中/失败过都跳过。
    /// `src` 为 None 时由 worker 自己查路径（扫描自动转码用，源文件丢失则静默跳过）。
    async fn spawn_transcode(&self, id: u64, src: Option<PathBuf>) -> Result<(), ApiError> {
        if self.transcode_path(id).exists() {
            return Ok(());
        }
        match self.store.get_transcode(id).await? {
            // done：产物存在；failed：不自动重试（留给用户手动触发）
            Some((status, _)) if status == "running" || status == "done" || status == "failed" => {
                return Ok(());
            }
            _ => {}
        }
        self.store.set_transcode_status(id, "running", None).await?;
        let worker = self.clone();
        tokio::spawn(async move {
            worker.transcode_worker(id, src).await;
        });
        Ok(())
    }

    /// 转码 worker：等全局信号量 → 在独立线程里跑 ffmpeg（阻塞子进程）→ 落库。
    async fn transcode_worker(self, video_id: u64, src: Option<PathBuf>) {
        let src = match src {
            Some(src) if src.exists() => src,
            _ => {
                // 自动入队时未传源路径：自行查库；源文件丢失则静默跳过，不刷错误任务。
                match self.store.video_path(video_id).await {
                    Ok(Some(path)) if path.exists() => path,
                    _ => {
                        let _ = self
                            .store
                            .set_transcode_status(video_id, "idle", None)
                            .await;
                        return;
                    }
                }
            }
        };
        let permit = match self.transcode_permits.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => {
                let _ = self
                    .store
                    .set_transcode_status(video_id, "failed", Some("信号量关闭".to_owned()))
                    .await;
                return;
            }
        };
        let ffmpeg = self.config.transcode_ffmpeg.clone();
        let out = self.transcode_path(video_id);
        let result = tokio::task::spawn_blocking(move || run_ffmpeg(&ffmpeg, &src, &out)).await;
        drop(permit);
        match result {
            Ok(Ok(())) => {
                let _ = self
                    .store
                    .set_transcode_status(video_id, "done", None)
                    .await;
            }
            Ok(Err(message)) => {
                let _ = self
                    .store
                    .set_transcode_status(video_id, "failed", Some(message))
                    .await;
            }
            Err(join_error) => {
                let _ = self
                    .store
                    .set_transcode_status(video_id, "failed", Some(format!("join: {join_error}")))
                    .await;
            }
        }
    }

    /// 扫描 worker：遍历目录 -> 探测元数据 + 内容哈希 -> 分批落库（增量跳过未变文件）。
    async fn scan_worker(self, task_id: u64, cancel: Arc<AtomicBool>, root: PathBuf) {
        let store = self.store.clone();
        store.update_scan_status(task_id, ScanStatus::Running).await;

        let exts = self.config.video_extensions.clone();
        let base_root = root.clone();
        let collect_root = root.clone();

        // 文件枚举是阻塞 IO，挪到独立线程。
        let files: Vec<PathBuf> =
            match tokio::task::spawn_blocking(move || collect_video_files(&collect_root, &exts))
                .await
            {
                Ok(files) => files,
                Err(join_err) => {
                    let _ = store
                        .fail_scan(task_id, format!("collect files failed: {join_err}"))
                        .await;
                    return;
                }
            };
        store.set_scan_total(task_id, files.len()).await;

        // 增量扫描：加载存量 (size, mtime) 指纹，未变化的文件跳过探测分析。
        let base_path_str = base_root.to_string_lossy().to_string();
        let signatures = store
            .existing_signatures(&base_path_str)
            .await
            .unwrap_or_default();
        let signatures = Arc::new(signatures);
        let hash_mode = self.config.hash_mode;

        let mut processed = 0usize;
        let mut added = 0usize;
        let mut duplicates = 0usize;
        let mut failed = 0usize;

        for chunk in files.chunks(scan_chunk()) {
            if cancel.load(Ordering::Relaxed) {
                let _ = store
                    .finish_scan(task_id, ScanStatus::Cancelled, None)
                    .await;
                self.active_scans.lock().await.remove(&task_id);
                return;
            }
            // 每批并发探测元数据 + 计算哈希（子进程/IO 密集，全部走 spawn_blocking）。
            let handles: Vec<_> = chunk
                .iter()
                .map(|path| {
                    let path = path.clone();
                    let base_root = base_root.clone();
                    let signatures = signatures.clone();
                    let hash_mode = hash_mode;
                    tokio::task::spawn_blocking(move || {
                        read_video_file(&path, &base_root, &signatures, hash_mode)
                    })
                })
                .collect();
            let mut batch: Vec<NewVideo> = Vec::with_capacity(chunk.len());
            for handle in handles {
                processed += 1;
                match handle.await {
                    Ok(Ok(Some(meta))) => batch.push(meta),
                    Ok(Ok(None)) => continue,
                    Ok(Err(err)) => {
                        failed += 1;
                        eprintln!("[DEBUG] scan video failed: {err}");
                    }
                    Err(join_err) => {
                        failed += 1;
                        eprintln!("[DEBUG] scan join failed: {join_err}");
                    }
                }
            }
            if !batch.is_empty() {
                match store.batch_upsert(&batch).await {
                    Ok((added_now, dup_now)) => {
                        added += added_now;
                        duplicates += dup_now;
                    }
                    Err(err) => {
                        eprintln!("[DEBUG] batch upsert failed: {err}");
                    }
                }
            }
            store
                .update_scan_progress(task_id, processed, added, duplicates, failed)
                .await;
        }

        let _ = store.finish_scan(task_id, ScanStatus::Done, None).await;
        self.active_scans.lock().await.remove(&task_id);

        // 扫描完成：自动把浏览器不可直接播放的新入库视频排队转码（受 AUTO_TRANSCODE 控制）。
        if self.config.auto_transcode {
            let candidates = store
                .transcode_candidates(&base_root)
                .await
                .unwrap_or_default();
            for id in candidates {
                if let Err(err) = self.spawn_transcode(id, None).await {
                    eprintln!("[DEBUG] auto transcode enqueue #{id} failed: {err}");
                }
            }
        }
    }

    // ---------------- 视频查询 ----------------

    pub(crate) async fn list_videos(&self, query: VideoQuery) -> Result<VideoPage, ApiError> {
        self.store.list_videos(query).await
    }

    pub(crate) async fn get_video(&self, id: u64) -> Result<Video, ApiError> {
        self.store
            .get_video(id)
            .await?
            .ok_or_else(|| ApiError::not_found("video not found"))
    }

    /// 返回视频原文件的绝对路径（供 /file 端点流式返回）。不存在返回 None。
    pub(crate) async fn video_path(&self, id: u64) -> Result<Option<PathBuf>, ApiError> {
        self.store.video_path(id).await
    }

    pub(crate) async fn update_video(
        &self,
        id: u64,
        request: UpdateVideoRequest,
    ) -> Result<Video, ApiError> {
        let mut video = self
            .store
            .get_video(id)
            .await?
            .ok_or_else(|| ApiError::not_found("video not found"))?;
        if let Some(note) = request.note {
            video.note = note.trim().to_owned();
            self.store.set_note(id, &video.note).await?;
        }
        if let Some(disposition) = request.disposition {
            let disp = Disposition::parse(&disposition);
            self.store.set_disposition(id, disp).await?;
            video.disposition = disp;
        }
        Ok(video)
    }

    pub(crate) async fn delete_video(&self, id: u64) -> Result<(), ApiError> {
        self.store.delete_video(id).await
    }

    // ---------------- 统计 / 重复 / 清理 ----------------

    pub(crate) async fn stats(&self) -> Result<Stats, ApiError> {
        self.store.stats().await
    }

    pub(crate) async fn duplicates(&self) -> Result<DuplicatePage, ApiError> {
        self.store.duplicates().await
    }

    pub(crate) async fn list_roots(&self) -> Result<RootsResponse, ApiError> {
        let rows = self.store.list_roots().await?;
        let roots = rows
            .into_iter()
            .map(|(path, count)| RootEntry { path, count })
            .collect();
        Ok(RootsResponse { roots })
    }

    /// 重复组决策：保留指定 id，其余标记 remove；传 None 则整组忽略（不打标）。
    pub(crate) async fn decide_duplicate(
        &self,
        hash: &str,
        keep_id: Option<u64>,
    ) -> Result<CleanupResult, ApiError> {
        let affected = self.store.decide_duplicate(hash, keep_id).await?;
        Ok(CleanupResult {
            removed_videos: affected,
        })
    }

    /// 应用人工决策：仅删除被标记为 `remove` 的索引行（磁盘文件不动）。
    pub(crate) async fn apply_decisions(&self) -> Result<CleanupResult, ApiError> {
        let removed = self.store.apply_decisions().await?;
        Ok(CleanupResult {
            removed_videos: removed,
        })
    }

    /// 清空所有 `remove` 标记（撤销清理决策，不删索引）。
    pub(crate) async fn clear_decisions(&self) -> Result<CleanupResult, ApiError> {
        let removed = self.store.clear_decisions().await?;
        Ok(CleanupResult {
            removed_videos: removed,
        })
    }

    pub(crate) async fn list_scans(&self, query: ScanQuery) -> Result<ScanPage, ApiError> {
        self.store.list_scans(query).await
    }
}

/// 落库存储层。单 `tokio_rusqlite::Connection`，所有 SQL 经 `conn.call` 串行化。
#[derive(Clone)]
pub(crate) struct VideoStore {
    conn: Connection,
}

impl VideoStore {
    pub(crate) async fn open(path: &Path) -> Result<Self, BackendError> {
        if let Some(parent) = path.parent()
            && !parent.exists()
        {
            fs::create_dir_all(parent).map_err(|e| {
                BackendError::filesystem(format!("create {} failed: {e}", parent.display()))
            })?;
        }
        let conn = Connection::open(path)
            .await
            .map_err(|e| BackendError::database(e.to_string()))?;
        conn.call(|c| c.execute_batch(SCHEMA_SQL))
            .await
            .map_err(|e| BackendError::database(e.to_string()))?;
        Ok(Self { conn })
    }

    // ---------- 扫描任务 ----------

    pub(crate) async fn create_scan_task(&self, root: &Path) -> Result<ScanTask, ApiError> {
        let root_string = root.to_string_lossy().to_string();
        let started_at = now();
        let conn = self.conn.clone();
        let stored_root = root_string.clone();
        let id = conn
            .call(move |c| -> rusqlite::Result<i64> {
                c.execute(
                    "INSERT INTO scan_tasks (root, status, started_at) VALUES (?1, 'pending', ?2)",
                    rusqlite::params![stored_root, started_at],
                )?;
                Ok(c.last_insert_rowid())
            })
            .await
            .map_err(map_tokio_err)?;
        Ok(ScanTask {
            id: id as u64,
            root: root_string,
            status: ScanStatus::Pending,
            total_files: 0,
            processed: 0,
            added: 0,
            duplicates: 0,
            failed: 0,
            error: None,
            started_at,
            finished_at: None,
        })
    }

    pub(crate) async fn set_scan_total(&self, id: u64, total: usize) {
        let conn = self.conn.clone();
        let _ = conn
            .call(move |c| -> rusqlite::Result<()> {
                c.execute(
                    "UPDATE scan_tasks SET total_files = ?1 WHERE id = ?2",
                    rusqlite::params![total as i64, id],
                )?;
                Ok(())
            })
            .await;
    }

    pub(crate) async fn update_scan_status(&self, id: u64, status: ScanStatus) {
        let status = status.as_str();
        let conn = self.conn.clone();
        let _ = conn
            .call(move |c| -> rusqlite::Result<()> {
                c.execute(
                    "UPDATE scan_tasks SET status = ?1 WHERE id = ?2",
                    rusqlite::params![status, id],
                )?;
                Ok(())
            })
            .await;
    }

    pub(crate) async fn update_scan_progress(
        &self,
        id: u64,
        processed: usize,
        added: usize,
        duplicates: usize,
        failed: usize,
    ) {
        let conn = self.conn.clone();
        let _ = conn
            .call(move |c| -> rusqlite::Result<()> {
                c.execute(
                    "UPDATE scan_tasks SET status='running', processed=?1, added=?2, duplicates=?3, failed=?4 WHERE id=?5",
                    rusqlite::params![
                        processed as i64,
                        added as i64,
                        duplicates as i64,
                        failed as i64,
                        id
                    ],
                )?;
                Ok(())
            })
            .await;
    }

    pub(crate) async fn finish_scan(&self, id: u64, status: ScanStatus, error: Option<String>) {
        let status = status.as_str();
        let finished_at = now();
        let conn = self.conn.clone();
        let _ = conn
            .call(move |c| -> rusqlite::Result<()> {
                c.execute(
                    "UPDATE scan_tasks SET status=?1, finished_at=?2, error=?3 WHERE id=?4",
                    rusqlite::params![status, finished_at, error, id],
                )?;
                Ok(())
            })
            .await;
    }

    pub(crate) async fn fail_scan(&self, id: u64, error: String) {
        self.finish_scan(id, ScanStatus::Failed, Some(error)).await;
    }

    pub(crate) async fn get_scan(&self, id: u64) -> Result<Option<ScanTask>, ApiError> {
        let conn = self.conn.clone();
        conn.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT id, root, status, total_files, processed, added, duplicates, failed, error, started_at, finished_at \
                 FROM scan_tasks WHERE id = ?1",
            )?;
            let mut rows = stmt.query(rusqlite::params![id])?;
            match rows.next()? {
                Some(row) => Ok(Some(scan_from_row(row)?)),
                None => Ok(None),
            }
        })
        .await
        .map_err(map_tokio_err)
    }

    pub(crate) async fn delete_scan(&self, id: u64) -> Result<DeleteScanResult, ApiError> {
        let conn = self.conn.clone();
        let (deleted_scans, deleted_videos) = conn
            .call(move |c| -> rusqlite::Result<(usize, usize)> {
                // 先删该任务根目录下已索引的视频（base_path 即扫描根），再删任务本身。
                let root: Option<String> = c
                    .query_row(
                        "SELECT root FROM scan_tasks WHERE id = ?1",
                        rusqlite::params![id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let deleted_videos = match root {
                    Some(root) => c.execute(
                        "DELETE FROM videos WHERE base_path = ?1",
                        rusqlite::params![root],
                    )?,
                    None => 0,
                };
                let deleted_scans = c.execute(
                    "DELETE FROM scan_tasks WHERE id = ?1",
                    rusqlite::params![id],
                )?;
                Ok((deleted_scans, deleted_videos))
            })
            .await
            .map_err(map_tokio_err)?;
        Ok(DeleteScanResult {
            deleted_scans,
            deleted_videos,
        })
    }

    /// 启动恢复：把残留的 running/pending 扫描任务标为 cancelled 并填 finished_at。
    /// 仅影响状态，不动任何已索引的视频行，也不碰磁盘文件。
    pub(crate) async fn recover_orphaned_scans(&self) {
        let conn = self.conn.clone();
        let _ = conn
            .call(move |c| -> rusqlite::Result<()> {
                c.execute(
                    "UPDATE scan_tasks SET status='cancelled', finished_at = ?1 \
                     WHERE status IN ('running','pending')",
                    rusqlite::params![now()],
                )?;
                Ok(())
            })
            .await;
    }

    pub(crate) async fn get_transcode(
        &self,
        video_id: u64,
    ) -> Result<Option<(String, Option<String>)>, ApiError> {
        let conn = self.conn.clone();
        conn.call(move |c| {
            Ok(c.query_row(
                "SELECT status, error FROM transcode_tasks WHERE video_id = ?1",
                rusqlite::params![video_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?)
        })
        .await
        .map_err(map_tokio_err)
    }

    pub(crate) async fn set_transcode_status(
        &self,
        video_id: u64,
        status: &str,
        error: Option<String>,
    ) -> Result<(), ApiError> {
        let conn = self.conn.clone();
        let status = status.to_owned();
        let error = error;
        let now = now();
        conn.call(move |c| {
            c.execute(
                "INSERT INTO transcode_tasks (video_id, status, error, started_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(video_id) DO UPDATE SET
                   status = excluded.status,
                   error  = excluded.error,
                   finished_at = CASE WHEN excluded.status IN ('done','failed') THEN ?4 ELSE transcode_tasks.finished_at END",
                rusqlite::params![video_id, status, error, now],
            )?;
            Ok(())
        })
        .await
        .map_err(map_tokio_err)
    }

    /// 该扫描根下、浏览器不可直接播放且没有转码产物的视频 ID（供扫描后自动转码）。
    pub(crate) async fn transcode_candidates(
        &self,
        base_path: &Path,
    ) -> Result<Vec<u64>, ApiError> {
        let root = base_path.to_string_lossy().to_string();
        let conn = self.conn.clone();
        conn.call(move |c| {
            let mut stmt =
                c.prepare("SELECT id, codec, container FROM videos WHERE base_path = ?1")?;
            let rows = stmt.query_map(rusqlite::params![root], |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            let mut ids = Vec::new();
            for row in rows.flatten() {
                if !is_browser_playable(&row.1, &row.2) {
                    ids.push(row.0);
                }
            }
            Ok(ids)
        })
        .await
        .map_err(map_tokio_err)
    }

    pub(crate) async fn list_scans(&self, query: ScanQuery) -> Result<ScanPage, ApiError> {
        let conn = self.conn.clone();
        conn.call(move |c| {
            let mut conditions = vec![];
            let mut params: Vec<rusqlite::types::Value> = vec![];
            if let Some(status) = query.status.filter(|s| !s.trim().is_empty()) {
                conditions.push("status = ?".to_owned());
                params.push(rusqlite::types::Value::Text(status));
            }
            let where_clause = if conditions.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", conditions.join(" AND "))
            };
            let total: i64 = c.query_row(
                &format!("SELECT COUNT(*) FROM scan_tasks {where_clause}"),
                rusqlite::params_from_iter(params.iter()),
                |r| r.get(0),
            )?;
            let limit = query.limit.unwrap_or(DEFAULT_PAGE_SIZE).clamp(1, MAX_PAGE_SIZE);
            let offset = query.offset.unwrap_or(0);
            let mut stmt = c.prepare(&format!(
                "SELECT id, root, status, total_files, processed, added, duplicates, failed, error, started_at, finished_at \
                 FROM scan_tasks {where_clause} ORDER BY id DESC LIMIT {limit} OFFSET {offset}"
            ))?;
            let items = stmt
                .query_map(rusqlite::params_from_iter(params.iter()), scan_from_row)?
                .collect::<Result<Vec<_>, _>>()?;
            let total_usize = total as usize;
            let next = next_offset(offset, items.len(), total_usize);
            Ok(ScanPage {
                items,
                total: total_usize,
                next_offset: next,
            })
        })
        .await
        .map_err(map_tokio_err)
    }

    // ---------- 增量指纹 ----------

    /// 加载某 base_path 下存量视频的 (size, mtime) 指纹，用于跳过未变文件。
    pub(crate) async fn existing_signatures(
        &self,
        base_path: &str,
    ) -> Result<HashMap<String, (u64, i64)>, ApiError> {
        let base = base_path.to_owned();
        let conn = self.conn.clone();
        conn.call(move |c| {
            let mut map = HashMap::new();
            let mut stmt = c.prepare(
                "SELECT relative_path, size_bytes, mtime FROM videos WHERE base_path = ?1",
            )?;
            let rows = stmt.query_map(rusqlite::params![base], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (rel, size, mtime) = row?;
                map.insert(rel, (size as u64, mtime));
            }
            Ok(map)
        })
        .await
        .map_err(map_tokio_err)
    }

    // ---------- 写入 ----------

    /// 批量 upsert：已存在（同 relative_path）则更新元数据；新增则入库。
    /// 返回 (新增数, 命中已存在数)。
    pub(crate) async fn batch_upsert(
        &self,
        videos: &[NewVideo],
    ) -> Result<(usize, usize), ApiError> {
        let videos = videos.to_vec();
        let now_ts = now();
        let conn = self.conn.clone();
        conn.call(move |c| -> rusqlite::Result<(usize, usize)> {
            let mut added = 0usize;
            let mut duplicates = 0usize;
            for v in &videos {
                let exists: i64 = c.query_row(
                    "SELECT COUNT(*) FROM videos WHERE relative_path = ?1",
                    rusqlite::params![v.relative_path],
                    |r| r.get(0),
                )?;
                if exists > 0 {
                    duplicates += 1;
                    c.execute(
                        "UPDATE videos SET base_path=?1, name=?2, extension=?3, size_bytes=?4, mtime=?5, \
                         content_hash=?6, container=?7, codec=?8, width=?9, height=?10, duration_ms=?11, \
                         bitrate=?12, fps=?13, audio_codec=?14, audio_channels=?15, audio_sample_rate=?16, \
                         updated_at=?17 WHERE relative_path=?18",
                        rusqlite::params![
                            v.base_path, v.name, v.extension, v.size_bytes as i64, v.mtime,
                            v.content_hash, v.container, v.codec, v.width.map(|x| x as i64), v.height.map(|x| x as i64),
                            v.duration_ms, v.bitrate, v.fps, v.audio_codec, v.audio_channels.map(|x| x as i64),
                            v.audio_sample_rate.map(|x| x as i64), now_ts, v.relative_path
                        ],
                    )?;
                } else {
                    added += 1;
                    c.execute(
                        "INSERT INTO videos \
                         (base_path, relative_path, name, extension, size_bytes, mtime, content_hash, \
                          container, codec, width, height, duration_ms, bitrate, fps, audio_codec, \
                          audio_channels, audio_sample_rate, created_at, updated_at, disposition) \
                         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?18,'undecided')",
                        rusqlite::params![
                            v.base_path, v.relative_path, v.name, v.extension, v.size_bytes as i64, v.mtime,
                            v.content_hash, v.container, v.codec, v.width.map(|x| x as i64), v.height.map(|x| x as i64),
                            v.duration_ms, v.bitrate, v.fps, v.audio_codec, v.audio_channels.map(|x| x as i64),
                            v.audio_sample_rate.map(|x| x as i64), now_ts
                        ],
                    )?;
                }
            }
            Ok((added, duplicates))
        })
        .await
        .map_err(map_tokio_err)
    }

    // ---------- 查询 ----------

    pub(crate) async fn list_videos(&self, query: VideoQuery) -> Result<VideoPage, ApiError> {
        let conn = self.conn.clone();
        conn.call(move |c| {
            let q = query.q.clone().filter(|s| !s.trim().is_empty()).unwrap_or_default();
            let container = query.container.filter(|s| !s.trim().is_empty());
            let codec = query.codec.filter(|s| !s.trim().is_empty());
            let resolution = query.resolution.filter(|s| !s.trim().is_empty());
            let root = query.root.filter(|s| !s.trim().is_empty());
            let min_duration = query.min_duration.unwrap_or(0.0);
            let duplicate_only = query.duplicate_only.unwrap_or(false);
            let hide_duplicates = query.hide_duplicates.unwrap_or(false);
            let has_audio = query.has_audio.unwrap_or(false);

            let sort = match query.sort.as_deref() {
                Some("size_desc") => "size_bytes DESC",
                Some("duration_desc") => "COALESCE(duration_ms, 0) DESC",
                Some("name") => "name ASC",
                // 宽高比排序：未知分辨率（NULL 值）排最后。ratio_desc=宽到窄（横屏在前），ratio_asc=窄到宽（竖屏在前）。
                Some("ratio_desc") => "(CAST(width AS REAL) / height) IS NULL, CAST(width AS REAL) / height DESC",
                Some("ratio_asc") => "(CAST(width AS REAL) / height) IS NULL, CAST(width AS REAL) / height ASC",
                _ => "id DESC",
            };
            let limit = query.limit.unwrap_or(DEFAULT_PAGE_SIZE).clamp(1, MAX_PAGE_SIZE);
            let offset = query.offset.unwrap_or(0);

            let mut conditions = vec![];
            let mut params: Vec<rusqlite::types::Value> = vec![];

            if !q.is_empty() {
                let pattern = format!("%{q}%");
                conditions.push("(name LIKE ? OR relative_path LIKE ?)".to_owned());
                params.push(rusqlite::types::Value::Text(pattern.clone()));
                params.push(rusqlite::types::Value::Text(pattern));
            }
            if let Some(container) = container {
                conditions.push("container = ?".to_owned());
                params.push(rusqlite::types::Value::Text(container));
            }
            if let Some(codec) = codec {
                conditions.push("codec = ?".to_owned());
                params.push(rusqlite::types::Value::Text(codec));
            }
            if let Some(resolution) = resolution {
                match resolution.as_str() {
                    "sd" => conditions.push("width IS NOT NULL AND height IS NOT NULL AND (CASE WHEN width > height THEN width ELSE height END) < 720".to_owned()),
                    "hd" => conditions.push("width IS NOT NULL AND height IS NOT NULL AND (CASE WHEN width > height THEN width ELSE height END) >= 720 AND (CASE WHEN width > height THEN width ELSE height END) < 1080".to_owned()),
                    "fhd" => conditions.push("width IS NOT NULL AND height IS NOT NULL AND (CASE WHEN width > height THEN width ELSE height END) >= 1080 AND (CASE WHEN width > height THEN width ELSE height END) < 2160".to_owned()),
                    "uhd" => conditions.push("width IS NOT NULL AND height IS NOT NULL AND (CASE WHEN width > height THEN width ELSE height END) >= 2160".to_owned()),
                    _ => {}
                }
            }
            if has_audio {
                conditions.push("audio_codec IS NOT NULL AND audio_codec != ''".to_owned());
            }
            if min_duration > 0.0 {
                conditions.push("duration_ms IS NOT NULL AND duration_ms >= ?".to_owned());
                params.push(rusqlite::types::Value::Real(min_duration * 1000.0));
            }
            if duplicate_only {
                conditions.push(
                    "content_hash IN (SELECT content_hash FROM videos GROUP BY content_hash HAVING COUNT(*) > 1)"
                        .to_owned(),
                );
            }
            if hide_duplicates {
                conditions.push(
                    "NOT EXISTS (SELECT 1 FROM videos other WHERE other.content_hash = videos.content_hash AND other.id < videos.id)"
                        .to_owned(),
                );
            }
            if let Some(root) = root {
                conditions.push("base_path = ?".to_owned());
                params.push(rusqlite::types::Value::Text(root));
            }

            let where_clause = if conditions.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", conditions.join(" AND "))
            };

            let total: i64 = {
                let mut stmt = c.prepare(&format!("SELECT COUNT(*) FROM videos {where_clause}"))?;
                stmt.query_row(rusqlite::params_from_iter(params.iter()), |r| r.get(0))?
            };
            let video_columns = "id, base_path, relative_path, name, extension, size_bytes, mtime, content_hash, container, codec, width, height, duration_ms, bitrate, fps, audio_codec, audio_channels, audio_sample_rate, note, created_at, updated_at, disposition";
            let sql = format!(
                "SELECT {video_columns} FROM videos {where_clause} ORDER BY {sort} LIMIT {limit} OFFSET {offset}"
            );
            let mut stmt = c.prepare(&sql)?;
            let items = stmt
                .query_map(rusqlite::params_from_iter(params.iter()), video_from_row)?
                .collect::<Result<Vec<Video>, _>>()?;
            let total_usize = total as usize;
            let next = next_offset(offset, items.len(), total_usize);
            Ok(VideoPage {
                items,
                total: total_usize,
                next_offset: next,
            })
        })
        .await
        .map_err(map_tokio_err)
    }

    pub(crate) async fn get_video(&self, id: u64) -> Result<Option<Video>, ApiError> {
        let conn = self.conn.clone();
        conn.call(move |c| {
            let mut stmt = c.prepare(&format!(
                "SELECT id, base_path, relative_path, name, extension, size_bytes, mtime, content_hash, \
                 container, codec, width, height, duration_ms, bitrate, fps, audio_codec, audio_channels, \
                 audio_sample_rate, note, created_at, updated_at, disposition FROM videos WHERE id = ?1"
            ))?;
            let mut rows = stmt.query(rusqlite::params![id])?;
            match rows.next()? {
                Some(row) => Ok(Some(video_from_row(row)?)),
                None => Ok(None),
            }
        })
        .await
        .map_err(map_tokio_err)
    }

    pub(crate) async fn video_path(&self, id: u64) -> Result<Option<PathBuf>, ApiError> {
        let conn = self.conn.clone();
        conn.call(move |c| {
            let row: Option<(String, String)> = c
                .query_row(
                    "SELECT base_path, relative_path FROM videos WHERE id = ?1",
                    rusqlite::params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            Ok(row.map(|(base, rel)| Path::new(&base).join(&rel)))
        })
        .await
        .map_err(map_tokio_err)
    }

    pub(crate) async fn set_note(&self, id: u64, note: &str) -> Result<(), ApiError> {
        let note = note.to_owned();
        let conn = self.conn.clone();
        conn.call(move |c| -> rusqlite::Result<()> {
            c.execute(
                "UPDATE videos SET note = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![note, now(), id],
            )?;
            Ok(())
        })
        .await
        .map_err(map_tokio_err)
    }

    pub(crate) async fn set_disposition(
        &self,
        id: u64,
        disposition: Disposition,
    ) -> Result<(), ApiError> {
        let disp = disposition.as_str().to_owned();
        let conn = self.conn.clone();
        conn.call(move |c| -> rusqlite::Result<()> {
            c.execute(
                "UPDATE videos SET disposition = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![disp, now(), id],
            )?;
            Ok(())
        })
        .await
        .map_err(map_tokio_err)
    }

    pub(crate) async fn delete_video(&self, id: u64) -> Result<(), ApiError> {
        let conn = self.conn.clone();
        conn.call(move |c| -> rusqlite::Result<()> {
            c.execute("DELETE FROM videos WHERE id = ?1", rusqlite::params![id])?;
            Ok(())
        })
        .await
        .map_err(map_tokio_err)
    }

    // ---------- 根目录 ----------

    pub(crate) async fn list_roots(&self) -> Result<Vec<(String, usize)>, ApiError> {
        let conn = self.conn.clone();
        conn.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT base_path, COUNT(*) FROM videos GROUP BY base_path ORDER BY base_path",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let mut out = vec![];
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
        .map_err(map_tokio_err)
    }

    // ---------- 统计 ----------

    pub(crate) async fn stats(&self) -> Result<Stats, ApiError> {
        let conn = self.conn.clone();
        conn.call(move |c| {
            let (total_videos, total_bytes): (i64, i64) = c.query_row(
                "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM videos",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let total_duration_ms: i64 = c.query_row(
                "SELECT COALESCE(SUM(duration_ms), 0) FROM videos WHERE duration_ms IS NOT NULL",
                [],
                |r| r.get(0),
            )?;
            let duplicate_groups: i64 = c.query_row(
                "SELECT COUNT(*) FROM (SELECT content_hash FROM videos GROUP BY content_hash HAVING COUNT(*) > 1)",
                [],
                |r| r.get(0),
            )?;
            let duplicate_videos: i64 = c.query_row(
                "SELECT COUNT(*) FROM videos WHERE content_hash IN (SELECT content_hash FROM videos GROUP BY content_hash HAVING COUNT(*) > 1)",
                [],
                |r| r.get(0),
            )?;
            let unique_videos: i64 = c.query_row(
                "SELECT COUNT(DISTINCT content_hash) FROM videos",
                [],
                |r| r.get(0),
            )?;

            // 可回收空间：每组重复仅留一份（最小 id），其余体积之和。
            let reclaimable_bytes: i64 = c.query_row(
                "SELECT COALESCE(SUM(size_bytes), 0) FROM videos v \
                 WHERE EXISTS (SELECT 1 FROM videos o WHERE o.content_hash = v.content_hash AND o.id < v.id)",
                [],
                |r| r.get(0),
            )?;

            let by_container = key_stat_query(
                c,
                "SELECT CASE WHEN container = '' OR container IS NULL THEN '未知' ELSE container END AS k, COUNT(*), COALESCE(SUM(size_bytes), 0) FROM videos GROUP BY k ORDER BY COUNT(*) DESC",
            )?;
            let by_codec = key_stat_query(
                c,
                "SELECT CASE WHEN codec = '' OR codec IS NULL THEN '未知' ELSE codec END AS k, COUNT(*), COALESCE(SUM(size_bytes), 0) FROM videos GROUP BY k ORDER BY COUNT(*) DESC",
            )?;
            let by_extension = key_stat_query(
                c,
                "SELECT CASE WHEN extension = '' OR extension IS NULL THEN '未知' ELSE extension END AS k, COUNT(*), COALESCE(SUM(size_bytes), 0) FROM videos GROUP BY k ORDER BY COUNT(*) DESC",
            )?;
            // 年份按 mtime 划分（视频通常无可靠拍摄时间，用修改时间近似）。
            let by_year = key_stat_query(
                c,
                "SELECT CASE WHEN mtime <= 0 THEN '未知' ELSE strftime('%Y', mtime, 'unixepoch') END AS k, COUNT(*), COALESCE(SUM(size_bytes), 0) FROM videos GROUP BY k ORDER BY k",
            )?;

            // 分辨率分桶（取最长边）。
            let mut res_stmt = c.prepare(
                "SELECT CASE \
                    WHEN width IS NULL OR height IS NULL THEN 'unknown' \
                    WHEN (CASE WHEN width > height THEN width ELSE height END) < 720 THEN 'sd' \
                    WHEN (CASE WHEN width > height THEN width ELSE height END) < 1080 THEN 'hd' \
                    WHEN (CASE WHEN width > height THEN width ELSE height END) < 2160 THEN 'fhd' \
                    ELSE 'uhd' END AS k, COUNT(*) \
                 FROM videos GROUP BY k",
            )?;
            let mut by_resolution = ResolutionBuckets::default();
            for row in res_stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
                let (bucket, count) = row?;
                match bucket.as_str() {
                    "sd" => by_resolution.sd = count as usize,
                    "hd" => by_resolution.hd = count as usize,
                    "fhd" => by_resolution.fhd = count as usize,
                    "uhd" => by_resolution.uhd = count as usize,
                    _ => by_resolution.unknown = count as usize,
                }
            }

            // 体积分桶。
            let mut size_stmt = c.prepare(
                "SELECT CASE \
                    WHEN size_bytes < 10485760 THEN 'tiny' \
                    WHEN size_bytes < 104857600 THEN 'small' \
                    WHEN size_bytes < 1073741824 THEN 'medium' \
                    ELSE 'large' END AS k, COUNT(*) \
                 FROM videos GROUP BY k",
            )?;
            let mut by_size = SizeBuckets::default();
            for row in size_stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
                let (bucket, count) = row?;
                match bucket.as_str() {
                    "tiny" => by_size.tiny = count as usize,
                    "small" => by_size.small = count as usize,
                    "medium" => by_size.medium = count as usize,
                    "large" => by_size.large = count as usize,
                    _ => {}
                }
            }

            Ok(Stats {
                total_videos: total_videos as usize,
                total_bytes: total_bytes as u64,
                total_duration_ms,
                duplicate_groups: duplicate_groups as usize,
                duplicate_videos: duplicate_videos as usize,
                unique_videos: unique_videos as usize,
                reclaimable_bytes: reclaimable_bytes as u64,
                by_container,
                by_codec,
                by_extension,
                by_year,
                by_resolution,
                by_size,
            })
        })
        .await
        .map_err(map_tokio_err)
    }

    // ---------- 重复 ----------

    pub(crate) async fn duplicates(&self) -> Result<DuplicatePage, ApiError> {
        let conn = self.conn.clone();
        conn.call(move |c| {
            let groups: Vec<(String, i64, i64)> = {
                let mut stmt = c.prepare(
                    "SELECT content_hash, COUNT(*), COALESCE(SUM(size_bytes), 0) \
                     FROM videos GROUP BY content_hash HAVING COUNT(*) > 1 ORDER BY COUNT(*) DESC",
                )?;
                let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                rows.collect::<Result<Vec<_>, _>>()?
            };
            let mut items = Vec::with_capacity(groups.len());
            for (hash, count, size) in groups {
                let mut stmt = c.prepare(
                    "SELECT id, base_path, relative_path, name, size_bytes FROM videos WHERE content_hash = ?1 ORDER BY id",
                )?;
                let rows = stmt.query_map(rusqlite::params![hash], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })?;
                let mut group_items = Vec::new();
                for row in rows {
                    let (id, base, rel, name, size_b) = row?;
                    group_items.push(DuplicateItem {
                        id: id as u64,
                        relative_path: rel,
                        name,
                        size_bytes: size_b as u64,
                        base_path: base,
                        file_url: String::new(),
                        thumb_url: None,
                    });
                }
                items.push(DuplicateGroup {
                    content_hash: hash,
                    count: count as usize,
                    size_bytes: size as u64,
                    items: group_items,
                });
            }
            let total = items.len();
            Ok(DuplicatePage {
                items,
                total,
                next_offset: None,
            })
        })
        .await
        .map_err(map_tokio_err)
    }

    /// 重复组决策：保留 keep_id，其余标记 remove；keep_id=None 则整组标记 undecided（撤销）。
    pub(crate) async fn decide_duplicate(
        &self,
        hash: &str,
        keep_id: Option<u64>,
    ) -> Result<usize, ApiError> {
        let hash = hash.to_owned();
        let conn = self.conn.clone();
        conn.call(move |c| -> rusqlite::Result<usize> {
            match keep_id {
                Some(keep) => {
                    c.execute(
                        "UPDATE videos SET disposition = CASE WHEN id = ?1 THEN 'keep' ELSE 'remove' END, updated_at = ?2 \
                         WHERE content_hash = ?3",
                        rusqlite::params![keep as i64, now(), hash],
                    )?;
                }
                None => {
                    c.execute(
                        "UPDATE videos SET disposition = 'undecided', updated_at = ?1 WHERE content_hash = ?2",
                        rusqlite::params![now(), hash],
                    )?;
                }
            }
            Ok(c.changes() as usize)
        })
        .await
        .map_err(map_tokio_err)
    }

    /// 删除所有被标记 remove 的索引行（磁盘文件不动）。
    pub(crate) async fn apply_decisions(&self) -> Result<usize, ApiError> {
        let conn = self.conn.clone();
        conn.call(move |c| -> rusqlite::Result<usize> {
            let n = c.execute("DELETE FROM videos WHERE disposition = 'remove'", [])?;
            Ok(n)
        })
        .await
        .map_err(map_tokio_err)
    }

    /// 清空所有 remove 标记（撤销清理决策）。
    pub(crate) async fn clear_decisions(&self) -> Result<usize, ApiError> {
        let conn = self.conn.clone();
        conn.call(move |c| -> rusqlite::Result<usize> {
            let n = c.execute(
                "UPDATE videos SET disposition = 'undecided', updated_at = ?1 WHERE disposition = 'remove'",
                rusqlite::params![now()],
            )?;
            Ok(n)
        })
        .await
        .map_err(map_tokio_err)
    }
}

// ---------------- 自由函数 ----------------

fn key_stat_query(c: &rusqlite::Connection, sql: &str) -> rusqlite::Result<Vec<KeyStat>> {
    let mut stmt = c.prepare(sql)?;
    let rows = stmt.query_map([], |r| {
        Ok(KeyStat {
            key: r.get(0)?,
            count: r.get(1)?,
            size_bytes: r.get::<_, i64>(2)? as u64,
        })
    })?;
    rows.collect()
}

fn scan_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScanTask> {
    let status: String = row.get(2)?;
    Ok(ScanTask {
        id: row.get(0)?,
        root: row.get(1)?,
        status: ScanStatus::parse(&status),
        total_files: row.get(3)?,
        processed: row.get(4)?,
        added: row.get(5)?,
        duplicates: row.get(6)?,
        failed: row.get(7)?,
        error: row.get(8)?,
        started_at: row.get(9)?,
        finished_at: row.get(10)?,
    })
}

fn video_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Video> {
    Ok(Video {
        id: row.get(0)?,
        base_path: row.get(1)?,
        relative_path: row.get(2)?,
        name: row.get(3)?,
        extension: row.get(4)?,
        size_bytes: row.get::<_, i64>(5)? as u64,
        mtime: row.get(6)?,
        content_hash: row.get(7)?,
        container: row.get(8)?,
        codec: row.get(9)?,
        width: row.get::<_, Option<i64>>(10)?.map(|v| v as u32),
        height: row.get::<_, Option<i64>>(11)?.map(|v| v as u32),
        duration_ms: row.get(12)?,
        bitrate: row.get(13)?,
        fps: row.get(14)?,
        audio_codec: row.get(15)?,
        audio_channels: row.get::<_, Option<i64>>(16)?.map(|v| v as u32),
        audio_sample_rate: row.get::<_, Option<i64>>(17)?.map(|v| v as u32),
        note: row.get(18)?,
        created_at: row.get(19)?,
        updated_at: row.get(20)?,
        disposition: {
            let raw: String = row.get(21)?;
            Disposition::parse(&raw)
        },
        file_url: String::new(),
        thumb_url: None,
    })
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn next_offset(offset: usize, returned: usize, total: usize) -> Option<usize> {
    let next = offset + returned;
    if next < total && returned > 0 {
        Some(next)
    } else {
        None
    }
}

/// 递归收集目录下所有匹配扩展名的视频文件（含符号链接指向的文件）。
/// 隐藏目录（如 `.evernote`、`.git`）整个跳过，不入库。
fn collect_video_files(root: &Path, exts: &[String]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    // filter_entry 才能在遍历前阻止深入隐藏目录（循环里 continue 拦不住下降）。
    let walker = WalkDir::new(root).into_iter().filter_entry(|e| {
        !(e.depth() > 0
            && e.file_type().is_dir()
            && e.file_name().to_string_lossy().starts_with('.'))
    });
    for entry in walker.filter_map(|e| e.ok()) {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if is_dts(path) {
            continue; // *.d.ts 的末段扩展名是 ts（TypeScript 声明文件），不是视频
        }
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if exts.iter().any(|e| e.eq_ignore_ascii_case(ext)) {
                files.push(path.to_path_buf());
            }
        }
    }
    files
}

/// `foo.d.ts` 的 `Path::extension()` 只会取末段 `ts`，会把声明文件误判为视频。
fn is_dts(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_ascii_lowercase().ends_with(".d.ts"))
        .unwrap_or(false)
}

/// 浏览器 `<video>` 能否直接播放该视频（编码 + 容器都白名单）。其余（如 tscc/wmv2 的老 AVI）需转码。
fn is_browser_playable(codec: &str, container: &str) -> bool {
    let codec = codec.to_ascii_lowercase();
    let container = container.to_ascii_lowercase();
    let codec_ok = matches!(
        codec.as_str(),
        "h264" | "avc1" | "hev1" | "hvc1" | "vp8" | "vp9" | "av1" | "mp4v" | "mpeg4"
    );
    let container_ok = matches!(
        container.as_str(),
        "mp4" | "webm" | "mov" | "m4v" | "ogg" | "ogv"
    );
    codec_ok && container_ok
}

/// 用 ffmpeg 把任意输入转成浏览器可播的 MP4（H.264 + AAC，faststart 便于流式起播）。
/// 同步阻塞调用，只归转码 worker 的 spawn_blocking 使用。
fn run_ffmpeg(ffmpeg: &str, src: &Path, out: &Path) -> Result<(), String> {
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("创建目录 {} 失败: {err}", parent.display()))?;
    }
    if out.exists() {
        fs::remove_file(out).ok(); // 断点残留：清掉后重转
    }
    let output = std::process::Command::new(ffmpeg)
        .args([
            "-y",
            "-i",
            &src.to_string_lossy(),
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-movflags",
            "+faststart",
            &out.to_string_lossy(),
        ])
        .output()
        .map_err(|err| format!("启动 ffmpeg 失败: {err}（检查 TRANSCODE_FFMPEG 是否在 PATH）"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let tail: String = stderr.chars().take(800).collect();
    Err(format!("ffmpeg 转码失败：{tail}"))
}

/// 用 ffmpeg 抽取一帧生成缩略图（宽 320 的 JPEG）。优先取第 1 秒；
/// 极短视频（<1s）第 1 秒可能无效，回退到第 0 帧。
fn run_ffmpeg_thumb(ffmpeg: &str, src: &Path, out: &Path) -> Result<(), String> {
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("创建目录 {} 失败: {err}", parent.display()))?;
    }
    let extract = |seek: &str| {
        std::process::Command::new(ffmpeg)
            .args([
                "-y",
                "-ss",
                seek,
                "-i",
                &src.to_string_lossy(),
                "-frames:v",
                "1",
                "-vf",
                "scale=320:-2",
                "-q:v",
                "4",
                &out.to_string_lossy(),
            ])
            .output()
    };
    for seek in ["1", "0"] {
        let output = extract(seek).map_err(|err| {
            format!("启动 ffmpeg 失败: {err}（检查 TRANSCODE_FFMPEG 是否在 PATH）")
        })?;
        if output.status.success() {
            return Ok(());
        }
    }
    let output = extract("1").map_err(|err| format!("启动 ffmpeg 失败: {err}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let tail: String = stderr.chars().take(800).collect();
    Err(format!("抽取缩略图失败：{tail}"))
}

/// 读取单个视频文件：探测元数据 + 内容哈希。未变化则返回 None（增量跳过）。
/// 全程只读，不修改原文件。
fn read_video_file(
    path: &Path,
    base: &Path,
    signatures: &HashMap<String, (u64, i64)>,
    hash_mode: HashMode,
) -> Result<Option<NewVideo>, String> {
    let meta = match fs::metadata(path) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Ok(None),
        Err(err) => return Err(format!("metadata {}: {err}", path.display())),
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let extension = ext_of(path);
    let size_bytes = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let relative_path = path
        .strip_prefix(base)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| path.to_string_lossy().to_string())
        .replace('\\', "/");
    // 文件未变化：跳过重探测，增量扫描由此从分钟级降到秒级。
    if signatures.get(&relative_path) == Some(&(size_bytes, mtime)) {
        return Ok(None);
    }

    let container_guess = extension.clone();
    let (video_meta, probe_verdict) = probe_video(path, &container_guess);
    if probe_verdict == Some(false) {
        // ffprobe 已确认无视频流：名义上是 .ts/.mp4 但内容不是视频
        // （如 TypeScript 源码、样例文本），不入库，也不计入失败的扫描项。
        return Ok(None);
    }
    let content_hash =
        hash_file(path, hash_mode).map_err(|err| format!("hash {}: {err}", path.display()))?;

    let duration_ms = video_meta.duration_ms;
    let taken_note = file_mtime(path);
    let _ = taken_note; // 视频无拍摄时间，mtime 已在列中

    Ok(Some(NewVideo {
        base_path: base.to_string_lossy().to_string(),
        relative_path,
        name,
        extension,
        size_bytes,
        mtime,
        content_hash,
        container: video_meta.container.unwrap_or_default(),
        codec: video_meta.codec.unwrap_or_default(),
        width: video_meta.width,
        height: video_meta.height,
        duration_ms,
        bitrate: video_meta.bitrate,
        fps: video_meta.fps,
        audio_codec: video_meta.audio_codec.unwrap_or_default(),
        audio_channels: video_meta.audio_channels,
        audio_sample_rate: video_meta.audio_sample_rate,
    }))
}

fn ext_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

fn map_tokio_err(error: tokio_rusqlite::Error<rusqlite::Error>) -> ApiError {
    ApiError::internal(format!("database error: {error}"))
}

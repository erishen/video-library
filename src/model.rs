use serde::{Deserialize, Serialize};

/// 序列化时把绝对路径的 HOME 前缀替换为 `~`，避免把用户主目录 / 用户名暴露给前端。
/// 服务端内部仍持有真实路径（文件读取依赖它），仅对外序列化时脱敏。
/// 注意：仅用于「纯展示」字段；凡前端会回传用作查询过滤的字段（如 `RootEntry.path`）
/// 不能脱敏，否则回传值无法匹配数据库里的真实 base_path。
fn serialize_masked_path<S: serde::Serializer>(
    value: &str,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let masked = if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() && value.starts_with(&home) {
            format!("~{}", &value[home.len()..])
        } else {
            value.to_string()
        }
    } else {
        value.to_string()
    };
    serializer.serialize_str(&masked)
}

/// 重复检测中人工决策的处置状态。
/// 仅影响「应用清理」行为（从索引移除，磁盘文件不动），不改变检测本身的展示。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Disposition {
    /// 未决定（默认）。
    #[default]
    Undecided,
    /// 人工指定保留。
    Keep,
    /// 人工指定删除（应用清理时从索引移除）。
    Remove,
}

impl Disposition {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Undecided => "undecided",
            Self::Keep => "keep",
            Self::Remove => "remove",
        }
    }

    pub(crate) fn parse(value: &str) -> Self {
        match value {
            "keep" => Self::Keep,
            "remove" => Self::Remove,
            _ => Self::Undecided,
        }
    }
}

/// 单条视频的持久化元数据。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Video {
    pub(crate) id: u64,
    /// 扫描根的绝对路径；`relative_path` 相对它。对外序列化时脱敏为 `~` 前缀（见 `serialize_masked_path`）。
    #[serde(serialize_with = "serialize_masked_path")]
    pub(crate) base_path: String,
    pub(crate) relative_path: String,
    pub(crate) name: String,
    pub(crate) extension: String,
    pub(crate) size_bytes: u64,
    /// 文件修改时间（Unix 秒）。增量扫描用它 + size 判定文件是否变化。
    pub(crate) mtime: i64,
    pub(crate) content_hash: String,
    /// 容器格式（mp4/mkv/mov…），优先来自 ffprobe，回退扩展名。
    pub(crate) container: String,
    /// 视频编码（h264/hevc/vp9/av1…）。
    pub(crate) codec: String,
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    /// 时长（毫秒）。
    pub(crate) duration_ms: Option<i64>,
    /// 总码率（bps）。
    pub(crate) bitrate: Option<i64>,
    /// 帧率（fps）。
    pub(crate) fps: Option<f64>,
    /// 音频编码（aac/mp3/opus…）。
    pub(crate) audio_codec: String,
    pub(crate) audio_channels: Option<u32>,
    pub(crate) audio_sample_rate: Option<u32>,
    /// 用户备注。
    pub(crate) note: String,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    /// 人工处置状态（重复检测用）。
    pub(crate) disposition: Disposition,
    /// 访问原视频文件的 URL（含短时签名 token，当 `API_KEY` 配置时）。
    pub(crate) file_url: String,
    /// 缩略图 URL。可能为 None（列表还没生成过；前端会用占位）。
    /// 由 `/api/videos/{id}/thumb` 按需生成并缓存，首次访问时才产生。
    pub(crate) thumb_url: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct NewVideo {
    pub(crate) base_path: String,
    pub(crate) relative_path: String,
    pub(crate) name: String,
    pub(crate) extension: String,
    pub(crate) size_bytes: u64,
    pub(crate) mtime: i64,
    pub(crate) content_hash: String,
    pub(crate) container: String,
    pub(crate) codec: String,
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    pub(crate) duration_ms: Option<i64>,
    pub(crate) bitrate: Option<i64>,
    pub(crate) fps: Option<f64>,
    pub(crate) audio_codec: String,
    pub(crate) audio_channels: Option<u32>,
    pub(crate) audio_sample_rate: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct VideoQuery {
    pub(crate) q: Option<String>,
    /// 只看内容重复的视频（content_hash 出现多次）。
    pub(crate) duplicate_only: Option<bool>,
    /// 隐藏重复视频：每组内容相同的视频仅保留一条（保留 id 最小者）。
    pub(crate) hide_duplicates: Option<bool>,
    /// 按容器格式过滤（如 mp4）。
    pub(crate) container: Option<String>,
    /// 按视频编码过滤（如 h264）。
    pub(crate) codec: Option<String>,
    /// 按分辨率档过滤：sd(<720) / hd(<1080) / fhd(<2160) / uhd(>=2160)。
    pub(crate) resolution: Option<String>,
    /// 只看带音频 / 无音频的视频。
    pub(crate) has_audio: Option<bool>,
    /// 最短时长过滤（秒），过滤极短视频。
    pub(crate) min_duration: Option<f64>,
    /// 只看指定扫描根目录（base_path）。默认不过滤。
    pub(crate) root: Option<String>,
    /// 排序：`newest`（默认，id 倒序）/ `size_desc`（体积大→小）/ `duration_desc`（时长长→短）/ `name`。
    pub(crate) sort: Option<String>,
    pub(crate) offset: Option<usize>,
    pub(crate) limit: Option<usize>,
}

#[derive(Serialize)]
pub(crate) struct VideoPage {
    pub(crate) items: Vec<Video>,
    pub(crate) total: usize,
    pub(crate) next_offset: Option<usize>,
}

/// 一个扫描根目录及其视频数量。
#[derive(Serialize)]
pub(crate) struct RootEntry {
    pub(crate) path: String,
    pub(crate) count: usize,
}

#[derive(Serialize)]
pub(crate) struct RootsResponse {
    pub(crate) roots: Vec<RootEntry>,
}

/// 手动覆盖备注。
#[derive(Debug, Deserialize)]
pub(crate) struct UpdateVideoRequest {
    pub(crate) note: Option<String>,
    pub(crate) disposition: Option<String>,
}

/// 重复组决策：指定要保留的那条视频 id。
#[derive(Debug, Deserialize)]
pub(crate) struct DecideKeepRequest {
    pub(crate) keep_id: u64,
}

/// 按 key 聚合的统计行（容器 / 编码 / 扩展名 / 年份等）。
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct KeyStat {
    pub(crate) key: String,
    pub(crate) count: usize,
    pub(crate) size_bytes: u64,
}

/// 按分辨率档分桶。
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct ResolutionBuckets {
    pub(crate) sd: usize,
    pub(crate) hd: usize,
    pub(crate) fhd: usize,
    pub(crate) uhd: usize,
    pub(crate) unknown: usize,
}

/// 按文件体积分桶。
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct SizeBuckets {
    pub(crate) tiny: usize,
    pub(crate) small: usize,
    pub(crate) medium: usize,
    pub(crate) large: usize,
}

/// 概览统计（仪表盘数据源）。
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct Stats {
    pub(crate) total_videos: usize,
    pub(crate) total_bytes: u64,
    pub(crate) total_duration_ms: i64,
    pub(crate) duplicate_groups: usize,
    pub(crate) duplicate_videos: usize,
    pub(crate) unique_videos: usize,
    /// 应用清理后可回收的空间（每组重复仅留一份，其余体积之和）。
    pub(crate) reclaimable_bytes: u64,
    pub(crate) by_container: Vec<KeyStat>,
    pub(crate) by_codec: Vec<KeyStat>,
    pub(crate) by_extension: Vec<KeyStat>,
    pub(crate) by_year: Vec<KeyStat>,
    pub(crate) by_resolution: ResolutionBuckets,
    pub(crate) by_size: SizeBuckets,
}

/// 重复组中的单条视频（带可访问的 file_url）。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct DuplicateItem {
    pub(crate) id: u64,
    pub(crate) relative_path: String,
    pub(crate) name: String,
    pub(crate) size_bytes: u64,
    /// 所在扫描根的绝对路径；对外序列化时脱敏为 `~` 前缀（见 `serialize_masked_path`）。
    #[serde(serialize_with = "serialize_masked_path")]
    pub(crate) base_path: String,
    pub(crate) file_url: String,
    pub(crate) thumb_url: Option<String>,
}

/// 一个内容重复组（同 content_hash）。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct DuplicateGroup {
    pub(crate) content_hash: String,
    pub(crate) count: usize,
    pub(crate) size_bytes: u64,
    pub(crate) items: Vec<DuplicateItem>,
}

#[derive(Serialize)]
pub(crate) struct DuplicatePage {
    pub(crate) items: Vec<DuplicateGroup>,
    pub(crate) total: usize,
    pub(crate) next_offset: Option<usize>,
}

// ---------------- 扫描任务 ----------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ScanStatus {
    #[default]
    Pending,
    Running,
    Done,
    Cancelled,
    Failed,
}

impl ScanStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    pub(crate) fn parse(value: &str) -> Self {
        match value {
            "running" => Self::Running,
            "done" => Self::Done,
            "cancelled" => Self::Cancelled,
            "failed" => Self::Failed,
            _ => Self::Pending,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ScanTask {
    pub(crate) id: u64,
    /// 扫描根的绝对路径；对外序列化时脱敏为 `~` 前缀（见 `serialize_masked_path`）。
    #[serde(serialize_with = "serialize_masked_path")]
    pub(crate) root: String,
    pub(crate) status: ScanStatus,
    pub(crate) total_files: usize,
    pub(crate) processed: usize,
    pub(crate) added: usize,
    pub(crate) duplicates: usize,
    pub(crate) failed: usize,
    pub(crate) error: Option<String>,
    pub(crate) started_at: i64,
    pub(crate) finished_at: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ScanQuery {
    pub(crate) status: Option<String>,
    pub(crate) offset: Option<usize>,
    pub(crate) limit: Option<usize>,
}

#[derive(Serialize)]
pub(crate) struct ScanPage {
    pub(crate) items: Vec<ScanTask>,
    pub(crate) total: usize,
    pub(crate) next_offset: Option<usize>,
}

#[derive(Serialize)]
pub(crate) struct DeleteScanResult {
    pub(crate) deleted_scans: usize,
    /// 一并删除的该扫描根目录下已索引视频数（磁盘文件不受影响）。
    pub(crate) deleted_videos: usize,
}

/// 单个视频的按需转码状态。`status`: idle / running / done / failed。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct TranscodeStatus {
    pub(crate) video_id: u64,
    pub(crate) status: String,
    pub(crate) error: Option<String>,
    /// 转码产物（H.264/AAC MP4）的访问 URL；仅 `done` 时存在。
    pub(crate) file_url: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct CleanupResult {
    pub(crate) removed_videos: usize,
}

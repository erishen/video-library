use std::{env, path::PathBuf};

/// 进程级配置，全部来自环境变量。对标 photo-library 的 config.rs。
#[derive(Clone, Debug)]
pub struct Config {
    pub host: String,
    pub port: u16,
    /// 视频库根目录，扫描时递归遍历。
    pub library_root: PathBuf,
    /// SQLite 数据库路径。
    pub db_path: PathBuf,
    /// 支持的视频扩展名（小写，无点）。
    pub video_extensions: Vec<String>,
    /// 每批并发探测数。视频元数据靠 ffprobe 子进程，过高会吃满 CPU/IO。
    pub scan_concurrency: usize,
    /// 内容哈希模式：`full`（整文件 blake3，精确）或 `fast`（首尾 1MB+尺寸+mtime，近似）。
    pub hash_mode: HashMode,
    /// 仪表盘前端目录（Rust 直接托管构建产物，`frontend/dist`）。
    pub frontend_dir: PathBuf,
    pub(crate) api_key: Option<String>,
    pub(crate) rate_limit_per_sec: u32,
    /// 文件端点签名 token 的密钥（派生自 `API_KEY`）。仅在配置了 `API_KEY` 时用于校验 `/file` 的 token。
    pub(crate) file_token_secret: [u8; 32],
    /// 转码产物目录（`<video_id>.mp4`）。按需把浏览器不支持的旧编码转成 H.264/AAC。
    pub transcode_dir: PathBuf,
    /// ffmpeg 可执行文件路径（`TRANSCODE_FFMPEG`，默认 `ffmpeg`）。
    pub transcode_ffmpeg: String,
    /// 扫描到浏览器不可直接播放的视频时自动转码（`AUTO_TRANSCODE`，默认开启）。
    pub auto_transcode: bool,
    /// 并行转码数（`TRANSCODE_CONCURRENCY`，默认 2）。ffmpeg 是 CPU/IO 大户，别开太高。
    pub transcode_concurrency: usize,
    /// 缩略图目录（`<video_id>.jpg`）。按需用 ffmpeg 抽一帧，首次访问时生成并缓存。
    pub thumb_dir: PathBuf,
}

/// 内容哈希策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HashMode {
    /// 流试整文件 blake3：任意比特变化都会改变哈希，去重最精确，但大文件慢。
    #[default]
    Full,
    /// 仅哈希文件首尾各 1MB + 尺寸 + mtime：极快，但仅能发现「完全相同或仅中段不同」的近似重复。
    Fast,
}

impl HashMode {
    pub(crate) fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "fast" => Self::Fast,
            _ => Self::Full,
        }
    }
}

impl Config {
    pub fn from_env() -> Self {
        let host = env::var("HOST").unwrap_or_else(|_| "127.0.0.1".to_owned());
        let port = env::var("PORT")
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(3200);
        let library_root = env::var("LIBRARY_ROOT")
            .unwrap_or_else(|_| "data/library".to_owned())
            .into();
        let db_path = env::var("DATABASE_PATH")
            .unwrap_or_else(|_| "data/app.db".to_owned())
            .into();
        let video_extensions = env::var("VIDEO_EXTENSIONS")
            .unwrap_or_else(|_| "mp4,mkv,mov,avi,webm,wmv,flv,m4v,mpg,mpeg,ts,3gp,ogv".to_owned());
        let scan_concurrency = env::var("SCAN_CONCURRENCY")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(4);
        let hash_mode = HashMode::parse(&env::var("HASH_MODE").unwrap_or_default());
        let frontend_dir = env::var("FRONTEND_DIR")
            .unwrap_or_else(|_| "frontend/dist".to_owned())
            .into();
        let api_key = env::var("API_KEY")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let rate_limit_per_sec = env::var("RATE_LIMIT_PER_SEC")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(60);
        let transcode_dir = env::var("TRANSCODE_DIR")
            .unwrap_or_else(|_| "data/transcoded".to_owned())
            .into();
        let transcode_ffmpeg = env::var("TRANSCODE_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned());
        let auto_transcode = env::var("AUTO_TRANSCODE")
            .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
            .unwrap_or(true);
        let transcode_concurrency = env::var("TRANSCODE_CONCURRENCY")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(2);
        let thumb_dir = env::var("THUMB_DIR")
            .unwrap_or_else(|_| "data/thumbs".to_owned())
            .into();

        Self {
            host,
            port,
            library_root,
            db_path,
            video_extensions: video_extensions
                .split(',')
                .map(|ext| ext.trim().trim_start_matches('.').to_ascii_lowercase())
                .filter(|ext| !ext.is_empty())
                .collect(),
            scan_concurrency,
            hash_mode,
            frontend_dir,
            api_key: api_key.clone(),
            rate_limit_per_sec,
            file_token_secret: derive_file_secret(api_key.as_deref()),
            transcode_dir,
            transcode_ffmpeg,
            auto_transcode,
            transcode_concurrency,
            thumb_dir,
        }
    }

    /// 是否已配置 `API_KEY`（用于鉴权与启动安全护栏）。
    pub fn is_secured(&self) -> bool {
        self.api_key.is_some()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            port: 3200,
            library_root: PathBuf::from("data/library"),
            db_path: PathBuf::from("data/app.db"),
            video_extensions: vec![
                "mp4".into(),
                "mkv".into(),
                "mov".into(),
                "avi".into(),
                "webm".into(),
                "wmv".into(),
                "flv".into(),
                "m4v".into(),
                "mpg".into(),
                "mpeg".into(),
                "ts".into(),
                "3gp".into(),
                "ogv".into(),
            ],
            scan_concurrency: 4,
            hash_mode: HashMode::Full,
            frontend_dir: PathBuf::from("frontend/dist"),
            api_key: None,
            rate_limit_per_sec: 60,
            file_token_secret: derive_file_secret(None),
            transcode_dir: PathBuf::from("data/transcoded"),
            transcode_ffmpeg: "ffmpeg".to_owned(),
            auto_transcode: true,
            transcode_concurrency: 2,
            thumb_dir: PathBuf::from("data/thumbs"),
        }
    }
}

/// 由 `API_KEY` 派生 32 字节文件签名密钥。
/// 未配置 key 时返回全零（此时 `/file` 不要求 token，本地默认行为）。
fn derive_file_secret(api_key: Option<&str>) -> [u8; 32] {
    match api_key {
        Some(key) => {
            let hash = blake3::hash(key.as_bytes());
            let mut secret = [0u8; 32];
            secret.copy_from_slice(hash.as_bytes());
            secret
        }
        None => [0u8; 32],
    }
}

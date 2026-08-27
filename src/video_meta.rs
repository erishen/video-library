use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::Path,
    time::UNIX_EPOCH,
};

use crate::config::HashMode;

/// 从视频容器/流中探测到的技术元数据。任一字段探测失败都静默降级为 `None`。
#[derive(Clone, Debug, Default)]
pub(crate) struct VideoMeta {
    pub(crate) container: Option<String>,
    pub(crate) codec: Option<String>,
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    pub(crate) duration_ms: Option<i64>,
    pub(crate) bitrate: Option<i64>,
    pub(crate) fps: Option<f64>,
    pub(crate) audio_codec: Option<String>,
    pub(crate) audio_channels: Option<u32>,
    pub(crate) audio_sample_rate: Option<u32>,
}

/// 探测视频元数据：优先用 ffprobe（若系统已安装 ffmpeg），失败时仅从扩展名猜容器。
/// 第二个返回值：`Some(true)`=ffprobe 确认含视频流；`Some(false)`=ffprobe 判定不是媒体
/// （运行成功但无视频流，或运行报错——如对 TypeScript 源码）。`None`=ffprobe 不可用，
/// 未做内容判定，退回纯扩展名过滤。全程只读，不修改原文件。
pub(crate) fn probe_video(path: &Path, fallback_container: &str) -> (VideoMeta, Option<bool>) {
    match ffprobe(path) {
        ProbeOutcome::Ok(meta, has_video_stream) => {
            let mut meta = meta;
            if meta.container.is_none() {
                meta.container = Some(fallback_container.to_owned());
            }
            (meta, Some(has_video_stream))
        }
        ProbeOutcome::NotMedia => (VideoMeta::default(), Some(false)),
        ProbeOutcome::Unavailable => {
            // ffprobe 不在 PATH：退回纯扩展名猜测，不做内容判定。
            let mut meta = VideoMeta::default();
            meta.container = Some(fallback_container.to_owned());
            (meta, None)
        }
    }
}

enum ProbeOutcome {
    /// ffprobe 正常完成并解析成功。
    Ok(VideoMeta, bool),
    /// ffprobe 运行了但报错，或成功但无视频流：判定为不是视频。
    NotMedia,
    /// ffprobe 命令本身不可用（不在 PATH）。
    Unavailable,
}

/// 调用 `ffprobe` 输出 JSON 并解析。区分「命令缺失 / 非媒体 / 正常解析」三种情况。
fn ffprobe(path: &Path) -> ProbeOutcome {
    let output = match std::process::Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            &path.to_string_lossy(),
        ])
        .output()
    {
        Ok(output) => output,
        Err(_) => return ProbeOutcome::Unavailable, // 找不到 ffprobe
    };
    if !output.status.success() {
        return ProbeOutcome::NotMedia; // ffprobe 能跑但读不了这个文件 → 不是媒体
    }
    let value: serde_json::Value = match serde_json::from_slice(&output.stdout) {
        Ok(value) => value,
        Err(_) => return ProbeOutcome::NotMedia,
    };

    let mut meta = VideoMeta::default();
    let mut has_video_stream = false;

    // 容器格式：format_name 可能是 "mov,mp4,m4a,3gp,3g2,mj2" 这类逗号列表。
    // 优先选与文件扩展名一致的别名（如 mp4），否则取第一个，避免把 mp4 显示成 "mov"。
    if let Some(format_name) = value
        .get("format")
        .and_then(|f| f.get("format_name"))
        .and_then(|v| v.as_str())
    {
        let aliases: Vec<&str> = format_name
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        let chosen = aliases
            .iter()
            .find(|a| Some(**a) == ext.as_deref())
            .or_else(|| aliases.first())
            .copied()
            .unwrap_or("");
        if !chosen.is_empty() {
            meta.container = Some(chosen.to_ascii_lowercase());
        }
    }

    // 时长 / 总码率（format 层）。
    if let Some(duration) = value
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(parse_json_number)
    {
        meta.duration_ms = Some((duration * 1000.0).round() as i64);
    }
    if let Some(bitrate) = value
        .get("format")
        .and_then(|f| f.get("bit_rate"))
        .and_then(parse_json_number)
    {
        meta.bitrate = Some(bitrate as i64);
    }

    // 遍历流：视频取第一条，音频取第一条。
    let streams = value.get("streams").and_then(|s| s.as_array());
    for stream in streams.into_iter().flatten() {
        let kind = stream
            .get("codec_type")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match kind {
            "video" => {
                has_video_stream = true;
                meta.codec = stream
                    .get("codec_name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_ascii_lowercase());
                meta.width = stream
                    .get("width")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);
                meta.height = stream
                    .get("height")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);
                // 帧率：优先 avg_frame_rate（"num/den"），解析失败回退 r_frame_rate。
                let rate = stream
                    .get("avg_frame_rate")
                    .and_then(|v| v.as_str())
                    .and_then(parse_rational)
                    .or_else(|| {
                        stream
                            .get("r_frame_rate")
                            .and_then(|v| v.as_str())
                            .and_then(parse_rational)
                    });
                meta.fps = rate;
            }
            "audio" => {
                meta.audio_codec = stream
                    .get("codec_name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_ascii_lowercase());
                meta.audio_channels = stream
                    .get("channels")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);
                meta.audio_sample_rate = stream
                    .get("sample_rate")
                    .and_then(parse_json_number)
                    .map(|v| v as u32);
            }
            _ => {}
        }
    }

    ProbeOutcome::Ok(meta, has_video_stream)
}

/// 把 ffprobe 的 number（可能是整数或浮点字符串）解析为 f64。
fn parse_json_number(value: &serde_json::Value) -> Option<f64> {
    if let Some(n) = value.as_f64() {
        return Some(n);
    }
    value.as_str().and_then(|s| s.trim().parse::<f64>().ok())
}

/// 解析 "30000/1001" 形式的帧率字符串。
fn parse_rational(value: &str) -> Option<f64> {
    let value = value.trim();
    if let Some((num, den)) = value.split_once('/') {
        let num: f64 = num.trim().parse().ok()?;
        let den: f64 = den.trim().parse().ok()?;
        if den.abs() > f64::EPSILON {
            return Some(num / den);
        }
        return None;
    }
    value.parse::<f64>().ok()
}

/// 文件 mtime（Unix 秒），用作兜底时间戳。
pub(crate) fn file_mtime(path: &Path) -> i64 {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// 计算内容哈希。Full=整文件 blake3（精确去重）；Fast=首尾各 1MB + 尺寸 + mtime（近似）。
pub(crate) fn hash_file(path: &Path, mode: HashMode) -> std::io::Result<String> {
    let meta = fs::metadata(path)?;
    let size = meta.len();
    let mtime = file_mtime(path);

    match mode {
        HashMode::Full => {
            let mut file = File::open(path)?;
            let mut hasher = blake3::Hasher::new();
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            Ok(hex(hasher.finalize().as_bytes()))
        }
        HashMode::Fast => {
            let mut hasher = blake3::Hasher::new();
            const HEAD: u64 = 1 << 20; // 1 MiB
            let mut file = File::open(path)?;
            let mut head = vec![0u8; HEAD.min(size) as usize];
            file.read_exact(&mut head)?;
            hasher.update(&head);
            // 文件>2MiB 时再读尾部 1MiB（seek 到 size-1MiB）。
            if size > 2 * HEAD {
                file.seek(SeekFrom::Start(size - HEAD))?;
                let mut tail = vec![0u8; HEAD as usize];
                file.read_exact(&mut tail)?;
                hasher.update(&tail);
            }
            hasher.update(&size.to_le_bytes());
            hasher.update(&mtime.to_le_bytes());
            Ok(hex(hasher.finalize().as_bytes()))
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

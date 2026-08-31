# video-library

[English documentation](./README.md)

本地视频库扫描与索引服务。把「一坨文件」的视频库变成**本地优先、可查询的视频数据集 / 索引层**——只读不写，绝不修改任何原视频文件。

定位对标同目录下的 `photo-library`（图片版），技术栈一致：Axum + SQLite(bundled) + blake3 + ffprobe + Vite + React 仪表盘。

## 它能做什么

- **扫描索引**：递归遍历视频目录，提取技术元数据并写入本地 SQLite（索引独立于文件树，可增量重扫）。
- **不改原文件**：全程只读——哈希、ffprobe 探测、流式预览都只读取，绝不触碰磁盘上的视频。
- **内容去重**：blake3 内容哈希，精确识别字节级重复（同名/不同名均可），估算可回收空间。
- **可查询索引**：按容器格式 / 编码 / 分辨率 / 体积 / 年份 / 是否含音频过滤；支持搜索、排序、分页。
- **仪表盘**：概览统计（总数 / 体积 / 时长 / 重复组 / 可回收空间）+ 视频库浏览 + 重复组管理 + 扫描控制 + **按目录过滤** + **默认隐藏重复**，Vite + React 构建。
- **浏览器内预览**：`/api/videos/{id}/file` 支持 HTTP Range，前端 `<video>` 可直接拖动进度播放。
- **按需转码与缩略图**：浏览器无法直接播放的编码会自动转码为 H.264/AAC；首帧缩略图在首次访问时抽取并缓存。

## 索引维度

| 字段 | 来源 | 说明 |
| --- | --- | --- |
| `content_hash` | blake3 整文件哈希 | 精确去重主键 |
| `container` | ffprobe `format_name` | mp4 / mkv / mov …（优先展示扩展名别名） |
| `codec` | ffprobe 视频流 | h264 / hevc / vp9 / av1 … |
| `width` / `height` | ffprobe | 分辨率 |
| `duration_ms` | ffprobe | 时长 |
| `bitrate` | ffprobe `format.bit_rate` | 总码率 |
| `fps` | ffprobe `avg_frame_rate` | 帧率 |
| `audio_codec` / `audio_channels` / `audio_sample_rate` | ffprobe 音频流 | 音频信息 |
| `size_bytes` / `mtime` | 文件系统 | 体积与修改时间（增量扫描指纹） |
| `note` / `disposition` | 用户 | 备注与人工处置（keep / remove） |

> 元数据靠 **ffprobe**（ffmpeg 套件）提取。若系统未安装 ffmpeg，扫描仍可完成，仅 `container` 回退为扩展名、其余技术字段留空。

## 快速开始

```bash
# 1. 确认已安装 ffmpeg（用于提取元数据，可选但推荐）
which ffprobe

# 2. 准备视频库目录，并在 .env 里设 LIBRARY_ROOT
cp .env.example .env
# 编辑 .env：LIBRARY_ROOT=/path/to/your/videos

# 3. 开发模式：同时启动后端与 Vite 前端（Ctrl+C 一起退出）
make dev
# 打开 http://127.0.0.1:5173 即仪表盘

# 或生产式：构建前端产物 + 后台常驻后端
make start
# 打开 http://127.0.0.1:3200 （Rust 直接托管 frontend/dist）
```

首次运行会自动建库（`DATABASE_PATH`，默认 `data/app.db`）。

## 配置（.env）

| 变量 | 默认 | 说明 |
| --- | --- | --- |
| `HOST` / `PORT` | `127.0.0.1` / `3200` | 监听地址 |
| `LIBRARY_ROOT` | `data/library` | 扫描根目录（绝对或相对路径） |
| `DATABASE_PATH` | `data/app.db` | SQLite 索引路径 |
| `VIDEO_EXTENSIONS` | `mp4,mkv,mov,avi,…` | 纳入扫描的扩展名 |
| `SCAN_CONCURRENCY` | `4` | 每批并发探测数 |
| `HASH_MODE` | `full` | `full`=整文件精确哈希；`fast`=首尾 1MB+尺寸+mtime 近似（大库更快） |
| `FRONTEND_DIR` | `frontend/dist` | 仪表盘目录（Vite 构建产物，Rust 直接托管） |
| `API_KEY` | 空 | 设后所有 `/api` 需 `x-api-key`，`/file` 改用短时签名 token；前端构建时自动注入该值 |
| `RATE_LIMIT_PER_SEC` | `60` | 每 IP 每秒请求上限 |
| `TRANSCODE_DIR` | `data/transcoded` | 转码产物目录（`<video_id>.mp4`） |
| `TRANSCODE_FFMPEG` | `ffmpeg` | ffmpeg 可执行文件路径 |
| `AUTO_TRANSCODE` | `1`（开启） | 扫描到浏览器不可直接播放的编码时自动转码为 H.264/AAC |
| `TRANSCODE_CONCURRENCY` | `2` | 并行转码数（ffmpeg 是 CPU/IO 大户，别开太高） |
| `THUMB_DIR` | `data/thumbs` | 缩略图缓存目录（`<video_id>.jpg`） |

> **安全约束**：`HOST` 为 `0.0.0.0` / 局域网 IP 等非回环地址时，**必须**设置 `API_KEY`，否则进程启动会被拒绝（防止视频索引与原文件在局域网内零鉴权裸奔）。确有特殊需求可用环境变量 `ALLOW_INSECURE_BIND=1` 跳过该检查（不推荐）。默认 `127.0.0.1` 仅本机访问，留空 `API_KEY` 即可免鉴权使用。

### 局域网安全共享

若要在局域网内共享仪表盘：

```bash
# 1. 生成一个强随机密钥
openssl rand -hex 32
# 2. 在 .env 里同时设置监听地址与密钥
HOST=0.0.0.0
API_KEY=<上一步生成的密钥>
# 3. 重新构建前端（会把 API_KEY 注入仪表盘，生产模式下请求自动带 x-api-key）
make fe-build
# 4. 启动（make start 后台常驻 / 或 cargo run 前台）
make start
```

浏览器打开 `http://<本机局域网IP>:3200` 即可。所有 `/api` 调用需 `x-api-key`、原视频文件走短时签名 token，目录结构在 API 响应里已脱敏为 `~` 前缀。

## API 速览

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | `/api/videos` | 视频列表（支持 `q`/`container`/`codec`/`resolution`/`has_audio`/`min_duration`/`duplicate_only`/`hide_duplicates`/`sort`/`offset`/`limit`） |
| GET / PATCH / DELETE | `/api/videos/{id}` | 单条视频（PATCH 可改 `note` / `disposition`） |
| GET | `/api/videos/{id}/file` | 原文件字节流，支持 `Range`（可选 `?token=`） |
| POST | `/api/scan` | 启动扫描（body `{"file":"绝对或相对目录"}`，缺省扫 `LIBRARY_ROOT`） |
| POST | `/api/scan/resolve` | 把文件夹名解析为外接盘上的绝对路径（前端「选本库子目录」用） |
| GET / DELETE | `/api/scan/{id}` | 扫描任务详情 / 删除 |
| POST | `/api/scan/{id}/cancel` | 取消进行中的扫描 |
| GET | `/api/stats` | 概览统计 |
| GET | `/api/roots` · `/api/volumes` | 扫描根目录 / 可用挂载盘 |
| GET | `/api/duplicates` | 内容重复组 |
| POST | `/api/duplicates/{hash}/keep` | 保留指定 id，其余标记 `remove` |
| POST | `/api/duplicates/{hash}/dismiss` | 整组忽略（撤销标记） |
| POST | `/api/cleanup/decisions` · `/api/cleanup/all` | 应用清理（仅删索引，不动磁盘）/ 清空标记 |

> **清理语义**：`keep` / `remove` 只是给索引打标；`apply` 只删除被标记 `remove` 的**索引行**，原视频文件始终保留在磁盘上——与「不修改原文件」的定位一致。

## 与 photo-library 的差异

- 元数据来源从 EXIF/感知哈希改为 **ffprobe**（容器 / 编码 / 分辨率 / 码率 / 帧率 / 音轨）。
- 不做模糊检测 / 主色 / 分类（视频无对应经典 CV 概念），索引维度聚焦技术参数。
- 文件端点支持 **HTTP Range**，适配浏览器 `<video>` 拖动进度。
- 去重为**精确内容哈希**（视频无可靠感知近邻方案），重复组可标记保留/清理。

前端同为 Vite + React（`frontend/`），开发模式由 Vite 代理 `/api` 到后端，生产构建产物 `frontend/dist` 由 Rust 直接托管。

## 开发

```bash
cargo build          # 调试构建
make dev             # 后端（release）+ Vite 前端，Ctrl+C 一起退出
make fe-install      # 首次安装前端依赖（npm install）
make fe-dev          # 仅启动 Vite 前端（代理 /api 到 3200 后端）
make fe-build        # 构建前端产物到 frontend/dist
make start           # 生产式后台启动（build 前端 + nohup 后端，日志 data/app.log）
cargo test           # 测试
```

## 相关文章
- [纯本地只读视频索引：blake3 内容去重与 Range 预览，我如何做到绝不改动一个原文件](https://erishen.cn/video_library/)

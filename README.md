# video-library

[中文文档](./README.zh.md)

A local video-library scanner & index service. Turns a "pile of files" video
collection into a **local-first, queryable video dataset / index layer** —
read-only, never modifies your original video files.

Positioned as the video sibling of
[`photo-library`](../photo-library) in the same directory, with a matching
stack: Axum + SQLite(bundled) + blake3 + ffprobe + Vite + React dashboard.

## Features

- **Scan & index** — recursively walks video directories, extracts technical
  metadata, and writes it to a local SQLite index (the index is independent of
  the file tree, so rescans are incremental).
- **Read-only by design** — hashing, ffprobe probing, and streaming preview only
  *read*; the service never touches your videos on disk.
- **Content dedup** — blake3 content hash identifies byte-exact duplicates (same
  or different names) and estimates recoverable space.
- **Queryable index** — filter by container / codec / resolution / size / year /
  has-audio; supports search, sort, and pagination.
- **Dashboard** — overview stats (total / size / duration / duplicate groups /
  recoverable space) + library browser + duplicate-group management + scan
  control + **folder filter** + **duplicates hidden by default**, built with
  Vite + React.
- **In-browser preview** — `/api/videos/{id}/file` supports HTTP Range, so the
  frontend `<video>` element can seek by dragging the progress bar.
- **On-demand transcode & thumbnails** — videos whose codec the browser can't
  play are auto-transcoded to H.264/AAC; a poster frame is extracted on first
  access and cached.

## Index dimensions

| Field | Source | Notes |
| --- | --- | --- |
| `content_hash` | blake3 full-file hash | exact-dedup primary key |
| `container` | ffprobe `format_name` | mp4 / mkv / mov … (extension alias preferred for display) |
| `codec` | ffprobe video stream | h264 / hevc / vp9 / av1 … |
| `width` / `height` | ffprobe | resolution |
| `duration_ms` | ffprobe | duration |
| `bitrate` | ffprobe `format.bit_rate` | total bitrate |
| `fps` | ffprobe `avg_frame_rate` | frame rate |
| `audio_codec` / `audio_channels` / `audio_sample_rate` | ffprobe audio stream | audio info |
| `size_bytes` / `mtime` | filesystem | size & modification time (incremental-scan fingerprint) |
| `note` / `disposition` | user | note & manual disposition (keep / remove) |

> Metadata is extracted with **ffprobe** (part of ffmpeg). If ffmpeg is not
> installed, scanning still completes — `container` falls back to the extension
> and the other technical fields stay empty.

## Quick start

```bash
# 1. Make sure ffmpeg is installed (extracts metadata; optional but recommended)
which ffprobe

# 2. Prepare your video library directory and set LIBRARY_ROOT in .env
cp .env.example .env
# edit .env: LIBRARY_ROOT=/path/to/your/videos

# 3. Dev mode: run the backend and the Vite frontend together (Ctrl+C exits both)
make dev
# open http://127.0.0.1:5173 for the dashboard

# Or production-style: build the frontend and run the backend as a daemon
make start
# open http://127.0.0.1:3200  (Rust serves frontend/dist directly)
```

The database is created automatically on first run (`DATABASE_PATH`, default
`data/app.db`).

## Configuration (.env)

| Variable | Default | Notes |
| --- | --- | --- |
| `HOST` / `PORT` | `127.0.0.1` / `3200` | bind address |
| `LIBRARY_ROOT` | `data/library` | scan root (absolute or relative path) |
| `DATABASE_PATH` | `data/app.db` | SQLite index path |
| `VIDEO_EXTENSIONS` | `mp4,mkv,mov,avi,…` | extensions to include in scanning |
| `SCAN_CONCURRENCY` | `4` | concurrent probes per batch |
| `HASH_MODE` | `full` | `full` = exact full-file hash; `fast` = first+last 1MB + size + mtime (faster for big libraries) |
| `FRONTEND_DIR` | `frontend/dist` | dashboard dir (Vite build output, served by Rust) |
| `API_KEY` | empty | when set, all `/api` require `x-api-key` and `/file` switches to short-lived signed tokens; the value is auto-injected into the frontend build |
| `RATE_LIMIT_PER_SEC` | `60` | per-IP request limit |
| `TRANSCODE_DIR` | `data/transcoded` | transcoded `<video_id>.mp4` output |
| `TRANSCODE_FFMPEG` | `ffmpeg` | ffmpeg binary path |
| `AUTO_TRANSCODE` | `1` (on) | auto-transcode browser-unsupported codecs to H.264/AAC |
| `TRANSCODE_CONCURRENCY` | `2` | parallel transcode jobs (ffmpeg is CPU/IO heavy — keep it low) |
| `THUMB_DIR` | `data/thumbs` | thumbnail cache (`<video_id>.jpg`) |

> **Security constraint**: when `HOST` is a non-loopback address (`0.0.0.0` /
> LAN IP), `API_KEY` **must** be set, otherwise the process refuses to start
> (preventing the video index and original files from being exposed on the LAN
> with zero auth). Set `ALLOW_INSECURE_BIND=1` to bypass this check in special
> cases (not recommended). The default `127.0.0.1` is local-only, so you can
> leave `API_KEY` empty for password-less local use.

### Secure LAN sharing

To share the dashboard on a LAN:

```bash
# 1. Generate a strong random key
openssl rand -hex 32
# 2. Set both the bind address and the key in .env
HOST=0.0.0.0
API_KEY=<key from step 1>
# 3. Rebuild the frontend (injects API_KEY so prod requests auto-send x-api-key)
make fe-build
# 4. Start (make start as daemon, or cargo run in foreground)
make start
```

Open `http://<lan-ip>:3200` in a browser. All `/api` calls require `x-api-key`,
original video files go through short-lived signed tokens, and directory
structure in API responses is masked to a `~` prefix.

## API overview

| Method | Path | Notes |
| --- | --- | --- |
| GET | `/api/videos` | video list (supports `q` / `container` / `codec` / `resolution` / `has_audio` / `min_duration` / `duplicate_only` / `hide_duplicates` / `sort` / `offset` / `limit`) |
| GET / PATCH / DELETE | `/api/videos/{id}` | single video (PATCH can set `note` / `disposition`) |
| GET | `/api/videos/{id}/file` | original file bytes, supports `Range` (optional `?token=`) |
| POST | `/api/scan` | start a scan (body `{"file":"absolute or relative dir"}`; defaults to `LIBRARY_ROOT`) |
| POST | `/api/scan/resolve` | resolve a folder name to an absolute path on an external disk (frontend "pick a subfolder of this library" uses it) |
| GET / DELETE | `/api/scan/{id}` | scan task detail / delete |
| POST | `/api/scan/{id}/cancel` | cancel an in-progress scan |
| GET | `/api/stats` | overview statistics |
| GET | `/api/roots` · `/api/volumes` | scan roots / available mounted volumes |
| GET | `/api/duplicates` | content-duplicate groups |
| POST | `/api/duplicates/{hash}/keep` | keep the given id, mark the rest `remove` |
| POST | `/api/duplicates/{hash}/dismiss` | dismiss the whole group (undo marks) |
| POST | `/api/cleanup/decisions` · `/api/cleanup/all` | apply cleanup (index only, no disk changes) / clear marks |

> **Cleanup semantics**: `keep` / `remove` only tag the index; `apply` only
> deletes the index rows marked `remove`. Original video files are always kept
> on disk — consistent with the "never modify originals" positioning.

## Differences from photo-library

- Metadata source switches from EXIF / perceptual hash to **ffprobe**
  (container / codec / resolution / bitrate / frame rate / audio tracks).
- No blur detection / dominant color / classification (video has no classic CV
  equivalent); index dimensions focus on technical parameters.
- The file endpoint supports **HTTP Range**, fitting browser `<video>` seeking.
- Dedup is **exact content hash** (no reliable perceptual near-duplicate scheme
  for video); duplicate groups can be marked keep / cleanup.

The frontend is also Vite + React (`frontend/`). In dev mode Vite proxies
`/api` to the backend; in production the build output `frontend/dist` is served
directly by Rust.

## Development

```bash
cargo build          # debug build
make dev             # backend (release) + Vite frontend, Ctrl+C exits both
make fe-install      # first-time frontend deps (npm install)
make fe-dev          # Vite frontend only (proxies /api to backend on 3200)
make fe-build        # build frontend into frontend/dist
make start           # production-style daemon (build frontend + nohup backend, log data/app.log)
cargo test           # tests
```

## Related Articles
- [Purely Local Read-Only Video Indexing: blake3 Content Deduplication and Range Preview, How I Never Modify a Single Original File](https://erishen.cn/video_library-en/)

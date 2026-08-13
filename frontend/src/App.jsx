import { useCallback, useEffect, useMemo, useRef, useState } from "react";

const TABS = [
  { id: "overview", label: "概览" },
  { id: "videos", label: "视频库" },
  { id: "duplicates", label: "重复" },
  { id: "scan", label: "扫描" }
];

const PAGE = 50;

/* 预加载深度：以当前视频为中心，向前 PRELOAD_BEHIND、向后 PRELOAD_AHEAD 个一起预热 */
const PRELOAD_BEHIND = 1;
const PRELOAD_AHEAD = 3;

/* 切换视频时的淡隐淡出时长（与 CSS transition 保持一致） */
const FADE_MS = 220;

const API = import.meta.env.VITE_API_BASE ?? "";

// 构建时由 vite.config.js 通过 define 注入（取自根目录 .env 的 API_KEY）。
// 后端设了 API_KEY 时，前端所有 /api 请求附带 x-api-key；留空则本地免鉴权。
const API_KEY = __VL_API_KEY__;

// 429 是瞬时限流（per-IP 令牌桶）。本地轮询/取消偶发 429 时应自动退避重试，
// 而不是立刻把「请求失败（429）」抛给 UI（否则连「取消」按钮都会被 429 卡住报错）。
async function request(path, options = {}, attempt = 0) {
  const response = await fetch(`${API}${path}`, {
    ...options,
    headers: {
      ...(options.body ? { "content-type": "application/json" } : {}),
      ...(API_KEY ? { "x-api-key": API_KEY } : {}),
      ...options.headers
    }
  });
  if (response.status === 204) return null;
  if (response.status === 429 && attempt < 3) {
    const wait = Math.min(1600, 400 * 2 ** attempt); // 400/800/1600ms 指数退避
    await new Promise((r) => setTimeout(r, wait));
    return request(path, options, attempt + 1);
  }
  const payload = await response.json().catch(() => null);
  if (!response.ok) {
    const base = payload?.message ?? `请求失败（${response.status}）`;
    const error = new Error(
      response.status === 429 ? `${base}：请求过于频繁，已重试仍失败，请稍后再试` : base
    );
    error.status = response.status;
    throw error;
  }
  return payload;
}

function formatBytes(n) {
  if (!n) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  const i = Math.floor(Math.log(n) / Math.log(1024));
  return (n / Math.pow(1024, i)).toFixed(i ? 1 : 0) + " " + units[i];
}

function formatDuration(ms) {
  if (ms == null) return "—";
  const s = Math.round(ms / 1000);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = s % 60;
  return [h ? h + "h" : null, m + "m", sec + "s"].filter(Boolean).join(" ");
}

function formatResolution(w, h) {
  if (!w || !h) return "—";
  return `${w}×${h}`;
}

const scanStatusLabel = {
  pending: "待开始",
  running: "扫描中",
  done: "已完成",
  failed: "失败",
  cancelled: "已取消"
};

const scanStatusClass = {
  pending: "badge-neutral",
  running: "badge-blue",
  done: "badge-green",
  failed: "badge-red",
  cancelled: "badge-neutral"
};

export default function App() {
  const [activeTab, setActiveTab] = useState("overview");
  const [health, setHealth] = useState("● 服务未连接");

  useEffect(() => {
    request("/health")
      .then((h) => setHealth(`● ${h.video_count} 个视频`))
      .catch(() => setHealth("● 服务未连接"));
  }, []);

  return (
    <>
      <header className="topbar">
        <div className="brand">🎬 Video Library</div>
        <nav className="tabs">
          {TABS.map((tab) => (
            <button
              key={tab.id}
              type="button"
              className={`tab${activeTab === tab.id ? " active" : ""}`}
              onClick={() => setActiveTab(tab.id)}
            >
              {tab.label}
            </button>
          ))}
        </nav>
        <div className="health">{health}</div>
      </header>

      <main>
        {activeTab === "overview" && <Overview />}
        {activeTab === "videos" && <Videos />}
        {activeTab === "duplicates" && <Duplicates />}
        {activeTab === "scan" && <ScanPanel />}
      </main>
    </>
  );
}

/* ---------------- 概览 ---------------- */

function Overview() {
  const [stats, setStats] = useState(null);
  const [error, setError] = useState("");

  const load = useCallback(async () => {
    setError("");
    try {
      setStats(await request("/api/stats"));
    } catch (cause) {
      setError(cause.message);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  if (error) return <p className="empty" role="alert">{error}</p>;
  if (!stats) return <p className="empty">加载中…</p>;

  return (
    <section className="panel">
      <div className="stat-strip">
        <StatCard value={stats.total_videos} label="视频总数" />
        <StatCard value={formatBytes(stats.total_bytes)} label="总体积" />
        <StatCard value={formatDuration(stats.total_duration_ms)} label="总时长" />
        <StatCard value={stats.duplicate_groups} label="重复组" alert={stats.duplicate_groups > 0} />
        <StatCard value={formatBytes(stats.reclaimable_bytes)} label="可回收空间" alert={stats.reclaimable_bytes > 0} />
        <StatCard value={stats.unique_videos} label="唯一视频" />
      </div>

      <div className="grid-2">
        <div className="card">
          <h3>按容器格式</h3>
          <div className="barlist"><BarList rows={stats.by_container} /></div>
        </div>
        <div className="card">
          <h3>按视频编码</h3>
          <div className="barlist"><BarList rows={stats.by_codec} /></div>
        </div>
        <div className="card">
          <h3>按分辨率</h3>
          <div className="barlist">
            <BarList rows={resolutionRows(stats.by_resolution)} />
          </div>
        </div>
        <div className="card">
          <h3>按文件体积</h3>
          <div className="barlist"><BarList rows={sizeRows(stats.by_size)} /></div>
        </div>
        <div className="card">
          <h3>按年份（修改时间）</h3>
          <div className="barlist"><BarList rows={stats.by_year} /></div>
        </div>
        <div className="card">
          <h3>按扩展名</h3>
          <div className="barlist"><BarList rows={stats.by_extension} /></div>
        </div>
      </div>
    </section>
  );
}

function StatCard({ value, label, alert }) {
  return (
    <div className={`stat-card${alert ? " alert" : ""}`}>
      <div className="value">{value}</div>
      <div className="label">{label}</div>
    </div>
  );
}

function BarList({ rows }) {
  if (!rows || rows.length === 0) return <div className="empty">无数据</div>;
  const max = Math.max(...rows.map((r) => r.count));
  return rows.map((r) => (
    <div className="bar-row" key={r.key}>
      <div className="bar-label" title={r.key}>{r.key}</div>
      <div className="bar-track">
        <div className="bar-fill" style={{ width: `${(r.count / max) * 100}%` }} />
      </div>
      <div className="bar-value">{r.count} · {formatBytes(r.size_bytes)}</div>
    </div>
  ));
}

function resolutionRows(b) {
  return [
    { key: "SD (<720)", count: b.sd },
    { key: "HD (<1080)", count: b.hd },
    { key: "FHD (<2160)", count: b.fhd },
    { key: "UHD (≥2160)", count: b.uhd },
    { key: "未知", count: b.unknown }
  ].filter((r) => r.count > 0);
}

function sizeRows(b) {
  return [
    { key: "极小 (<10MB)", count: b.tiny },
    { key: "小 (<100MB)", count: b.small },
    { key: "中 (<1GB)", count: b.medium },
    { key: "大 (≥1GB)", count: b.large }
  ].filter((r) => r.count > 0);
}

/* ---------------- 视频库 ---------------- */

// 目录下拉里把超长扫描根路径缩成「…/倒数两段」，避免原生 <select> 选项过宽
function dirLabel(p) {
  const parts = p.split("/").filter(Boolean);
  return parts.length > 2 ? "…/" + parts.slice(-2).join("/") : p;
}

const EMPTY_FILTERS = {
  q: "",
  container: "",
  codec: "",
  resolution: "",
  hasAudio: false,
  minDuration: "",
  dupOnly: false,
  hideDup: true,
  root: "",
  sort: "ratio_desc"
};

function Videos() {
  const [filters, setFilters] = useState(EMPTY_FILTERS);
  const [offset, setOffset] = useState(0);
  const [page, setPage] = useState(null);
  const [options, setOptions] = useState({ containers: [], codecs: [], roots: [] });
  const [error, setError] = useState("");
  const [preview, setPreview] = useState(null);
  // 弹窗自动轮播：状态放父组件，切到下一个视频（key 重挂载）时不会丢失
  const [autoPlay, setAutoPlay] = useState(false);
  const [autoInterval, setAutoInterval] = useState(5); // 固定间隔模式下的秒数
  const [autoMode, setAutoMode] = useState("interval"); // "interval" | "end"（播完再切）
  // 预载深度（向后预热的视频数），可在播放栏实时调整；默认对齐 PRELOAD_AHEAD
  const [preloadAhead, setPreloadAhead] = useState(PRELOAD_AHEAD);
  // 全屏：目标用父组件的稳定容器（不被 key 重挂载）。切视频时容器仍是全屏，
  // 下一个视频自动续播且保持全屏；浏览器 requestFullscreen 需用户手势，故由按钮点击触发。
  const [fullscreen, setFullscreen] = useState(false);
  const fsRef = useRef(null);
  // 切换视频的淡隐淡出：覆盖层淡入（淡出旧）→ 延时换源 → 新视频 canplay 后淡出（淡入新）
  const [transitioning, setTransitioning] = useState(false);
  const navTimer = useRef(null);

  // 容器/编码下拉选项来自概览统计；目录下拉来自 /api/roots（每个扫描根 + 视频数）
  useEffect(() => {
    request("/api/stats")
      .then((s) => setOptions((o) => ({
        ...o,
        containers: s.by_container ?? [],
        codecs: s.by_codec ?? [],
      })))
      .catch(() => {});
    request("/api/roots")
      .then((r) => setOptions((o) => ({ ...o, roots: r.roots ?? [] })))
      .catch(() => {});
  }, []);

  const load = useCallback(async () => {
    setError("");
    try {
      const params = new URLSearchParams();
      const f = filters;
      if (f.q.trim()) params.set("q", f.q.trim());
      if (f.container) params.set("container", f.container);
      if (f.codec) params.set("codec", f.codec);
      if (f.resolution) params.set("resolution", f.resolution);
      if (f.hasAudio) params.set("has_audio", "true");
      if (f.minDuration) params.set("min_duration", f.minDuration);
      if (f.dupOnly) params.set("duplicate_only", "true");
      if (f.hideDup) params.set("hide_duplicates", "true");
      if (f.root) params.set("root", f.root);
      if (f.sort) params.set("sort", f.sort);
      params.set("limit", String(PAGE));
      params.set("offset", String(offset));
      setPage(await request(`/api/videos?${params}`));
    } catch (cause) {
      setError(cause.message);
    }
  }, [filters, offset]);

  useEffect(() => {
    void load();
  }, [load]);

  // 同步全屏状态：容器进入/退出全屏（含用户按 Esc）时，document.fullscreenElement 变化
  useEffect(() => {
    const onChange = () => setFullscreen(!!document.fullscreenElement);
    document.addEventListener("fullscreenchange", onChange);
    return () => document.removeEventListener("fullscreenchange", onChange);
  }, []);

  function toggleFullscreen() {
    const el = fsRef.current;
    if (!el) return;
    if (document.fullscreenElement) {
      document.exitFullscreen().catch(() => {});
    } else {
      const p = el.requestFullscreen?.();
      if (p) p.catch(() => {});
    }
  }

  // 关闭弹窗时若处于全屏，先退出全屏（否则空容器会卡在全屏）
  function closePreview() {
    if (navTimer.current) clearTimeout(navTimer.current);
    setTransitioning(false);
    if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
    setPreview(null);
  }

  // 统一的前后切换入口：先让覆盖层淡入（淡出当前视频），到 FADE_MS 再真正换源；
  // 新视频就绪后由 VideoPreview 的 onReady 关闭覆盖层（淡入新视频）。transitioning
  // 期间忽略重复触发，避免动画被打断。
  function navigate(delta) {
    if (transitioning) return;
    const target = items[previewIndex + delta];
    if (!target) return;
    if (navTimer.current) clearTimeout(navTimer.current);
    setTransitioning(true);
    navTimer.current = window.setTimeout(() => {
      setPreview(target);
      // 兜底：若新视频长时间未触发 onReady，也强制结束过渡，避免覆盖层卡死
      navTimer.current = window.setTimeout(() => setTransitioning(false), 2500);
    }, FADE_MS);
  }

  function setFilter(key, value) {
    setFilters((prev) => ({ ...prev, [key]: value }));
    setOffset(0);
  }

  function reset() {
    setFilters(EMPTY_FILTERS);
    setOffset(0);
  }

  const items = page?.items ?? [];

  // 预览弹窗在列表内前后切换
  const previewIndex = preview ? items.findIndex((v) => v.id === preview.id) : -1;
  const canPrev = previewIndex > 0;
  const canNext = previewIndex >= 0 && previewIndex < items.length - 1;
  // 相邻视频预加载在 VideoPreview 内按播放列表实现（含转码产物优先），不再在此计算

  return (
    <section className="panel">
      <div className="filters">
        <input
          type="text"
          value={filters.q}
          onChange={(e) => setFilter("q", e.target.value)}
          placeholder="搜索文件名 / 路径…"
        />
        <select
          value={filters.root}
          onChange={(e) => { setFilter("root", e.target.value); setOffset(0); }}
          title={filters.root || "所有目录"}
        >
          <option value="">所有目录</option>
          {options.roots.map((r) => (
            <option key={r.path} value={r.path} title={r.path}>
              {dirLabel(r.path)} ({r.count})
            </option>
          ))}
        </select>
        <select value={filters.container} onChange={(e) => setFilter("container", e.target.value)}>
          <option value="">容器格式</option>
          {options.containers.map((c) => (
            <option key={c.key} value={c.key}>{c.key} ({c.count})</option>
          ))}
        </select>
        <select value={filters.codec} onChange={(e) => setFilter("codec", e.target.value)}>
          <option value="">编码</option>
          {options.codecs.map((c) => (
            <option key={c.key} value={c.key}>{c.key} ({c.count})</option>
          ))}
        </select>
        <select value={filters.resolution} onChange={(e) => setFilter("resolution", e.target.value)}>
          <option value="">分辨率</option>
          <option value="sd">SD (&lt;720)</option>
          <option value="hd">HD (&lt;1080)</option>
          <option value="fhd">FHD (&lt;2160)</option>
          <option value="uhd">UHD (≥2160)</option>
        </select>
        <select value={filters.hasAudio ? "true" : ""} onChange={(e) => setFilter("hasAudio", e.target.value === "true")}>
          <option value="">音频</option>
          <option value="true">有音频</option>
        </select>
        <input
          type="number"
          value={filters.minDuration}
          onChange={(e) => setFilter("minDuration", e.target.value)}
          placeholder="最短秒数"
          min="0"
          step="1"
        />
        <label><input type="checkbox" checked={filters.dupOnly} onChange={(e) => setFilter("dupOnly", e.target.checked)} /> 仅重复</label>
        <label><input type="checkbox" checked={filters.hideDup} onChange={(e) => setFilter("hideDup", e.target.checked)} /> 隐藏重复</label>
        <select value={filters.sort} onChange={(e) => setFilter("sort", e.target.value)}>
          <option value="">最新</option>
          <option value="size_desc">体积↓</option>
          <option value="duration_desc">时长↓</option>
          <option value="name">名称</option>
          <option value="ratio_desc">比例↓（横屏→竖屏）</option>
          <option value="ratio_asc">比例↑（竖屏→横屏）</option>
        </select>
        <button type="button" className="ghost" onClick={reset}>重置</button>
      </div>

      {error && <p className="error" role="alert">{error}</p>}

      {items.length === 0 ? (
        <div className="empty">暂无视频，去「扫描」标签添加目录。</div>
      ) : (
        <div className="video-list">
          {items.map((v) => (
            <div key={v.id} className="video-card" onClick={() => setPreview(v)}>
              {v.thumb_url ? (
                <img
                  className="video-thumb-img"
                  src={v.thumb_url}
                  alt=""
                  loading="lazy"
                  onError={(e) => { e.currentTarget.style.display = "none"; }}
                />
              ) : (
                <div className="video-thumb">▶</div>
              )}
              <div className="video-info">
                <div className="name" title={v.name}>{v.name}</div>
                <div className="meta">
                  {formatResolution(v.width, v.height)} · {v.codec || "—"} · {formatDuration(v.duration_ms)}<br />
                  {formatBytes(v.size_bytes)} · {v.container || v.extension}
                  {v.audio_codec ? <> · <span className="tag">{v.audio_codec}</span></> : null}
                </div>
              </div>
            </div>
          ))}
        </div>
      )}

      <div className="pager">
        <button
          type="button"
          className="ghost"
          disabled={offset === 0}
          onClick={() => setOffset(Math.max(0, offset - PAGE))}
        >
          ← 上一页
        </button>
        {page?.next_offset != null && (
          <button type="button" onClick={() => setOffset(page.next_offset)}>下一页 →</button>
        )}
      </div>

      <div ref={fsRef} className="preview-fs-root">
        {preview && (
          <VideoPreview
            key={preview.id}
            video={preview}
            onClose={closePreview}
            onNavigate={navigate}
            onReady={() => setTransitioning(false)}
            canPrev={canPrev}
            canNext={canNext}
            position={previewIndex >= 0 ? `${previewIndex + 1} / ${items.length}` : null}
            playlist={items}
            index={previewIndex}
            preloadAhead={preloadAhead}
            onPreloadAheadChange={setPreloadAhead}
            autoPlay={autoPlay}
            autoInterval={autoInterval}
            autoMode={autoMode}
            onAutoPlayChange={setAutoPlay}
            onIntervalChange={setAutoInterval}
            onModeChange={setAutoMode}
            fullscreen={fullscreen}
            onToggleFullscreen={toggleFullscreen}
          />
        )}
        {preview && <div className={`video-fade${transitioning ? " show" : ""}`} aria-hidden="true" />}
      </div>
    </section>
  );
}

/* 浏览器 <video> 直接支持的编码/容器；其余（如 tscc/wmv2 的老 AVI）需转码才能播 */
const BROWSER_VIDEO_CODECS = ["h264", "avc1", "hevc", "hev1", "hvc1", "vp8", "vp9", "av1", "mp4v", "mpeg4"];

function isBrowserPlayable(v) {
  const codec = (v?.codec || "").toLowerCase();
  const container = (v?.container || "").toLowerCase();
  return BROWSER_VIDEO_CODECS.includes(codec) && ["mp4", "webm", "mov", "m4v", "ogg", "ogv"].includes(container);
}

function VideoPreview({ video, onClose, onNavigate, onReady, canPrev, canNext, position, playlist, index, preloadAhead, onPreloadAheadChange, autoPlay, autoInterval, autoMode, onAutoPlayChange, onIntervalChange, onModeChange, fullscreen, onToggleFullscreen }) {
  const [detail, setDetail] = useState(null);
  const [transcode, setTranscode] = useState(null); // {status, error, file_url}
  const [playError, setPlayError] = useState(false);
  const videoRef = useRef(null);

  const d = detail ?? video;
  const done = transcode?.status === "done" && transcode.file_url;
  const src = done ? transcode.file_url : video.file_url;
  // mp4/webm 等浏览器容器不再展示转码按钮：即使解码失败也不提供（用户明确不需要）。
  const needsTranscode = !isBrowserPlayable(d) && (!done || playError);
  const busy = transcode?.status === "running" || transcode?.status === "pending";

  // 组件重挂载（切到下一个视频，key=video.id）时 src 是全新值，靠 autoPlay 自然起播；
  // 只有「同一元素上 src 原地变化」（转码 done 切到产物）才需要显式 load()+play()——
  // 若在刚提交 src 的新元素上立刻 load()，Safari 会取消初始加载导致黑屏不播。
  const prevSrcRef = useRef(src);
  useEffect(() => {
    const el = videoRef.current;
    if (!el) return;
    if (prevSrcRef.current !== src) {
      prevSrcRef.current = src;
      el.load();
    }
    el.play().catch(() => {});
  }, [src]);

  useEffect(() => {
    request(`/api/videos/${video.id}`).then(setDetail).catch(() => {});
  }, [video.id]);

  useEffect(() => {
    request(`/api/videos/${video.id}/transcode`).then(setTranscode).catch(() => {});
  }, [video.id]);

  // 预加载：以当前视频为中心，向前 PRELOAD_BEHIND、向后 PRELOAD_AHEAD 个一起预热。
  // 每个待预载视频优先取「转码产物」（若已 done），否则回退原文件；切换时资源已在
  // 浏览器缓存里，秒开不转圈。深度可调，自动连播时后续若干视频均已就绪。
  const preloadItems = useMemo(() => {
    if (!playlist || index < 0) return [];
    const out = [];
    const lo = Math.max(0, index - PRELOAD_BEHIND);
    const hi = Math.min(playlist.length - 1, index + preloadAhead);
    for (let i = lo; i <= hi; i++) {
      if (i === index) continue;
      out.push(playlist[i]);
    }
    return out;
  }, [playlist, index, preloadAhead]);

  const [preloadSources, setPreloadSources] = useState([]); // [{ id, url }]
  useEffect(() => {
    let cancelled = false;
    Promise.all(
      preloadItems.map((v) =>
        request(`/api/videos/${v.id}/transcode`)
          .then((t) => (t?.status === "done" && t.file_url ? t.file_url : v.file_url))
          .catch(() => v.file_url)
      )
    ).then((urls) => {
      if (!cancelled) {
        setPreloadSources(preloadItems.map((v, i) => ({ id: v.id, url: urls[i] })));
      }
    });
    return () => { cancelled = true; };
  }, [preloadItems]);

  // 运行中转码：轮询直到 done/failed。
  useEffect(() => {
    if (!transcode || (transcode.status !== "running" && transcode.status !== "pending")) return;
    const timer = setInterval(async () => {
      try {
        const s = await request(`/api/videos/${video.id}/transcode`);
        setTranscode(s);
        if (s.status === "done" || s.status === "failed") clearInterval(timer);
      } catch {
        clearInterval(timer);
      }
    }, 2000);
    return () => clearInterval(timer);
  }, [transcode, video.id]);

  // 自动轮播定时切到下一个：仅「固定间隔」模式用定时器（播完再切模式例外——视频不可播时兜底用间隔前进，避免卡死）；
  // 切视频、改间隔/模式、开关都会重置倒计时，到最后一个停住
  useEffect(() => {
    if (!autoPlay || !canNext) return undefined;
    if (autoMode === "end" && !playError) return undefined; // 播完再切由 onEnded 触发
    const timer = setTimeout(() => onNavigate(1), autoInterval * 1000);
    return () => clearTimeout(timer);
  }, [autoPlay, autoInterval, autoMode, playError, video.id, canNext, onNavigate]);

  useEffect(() => {
    function onKeyDown(event) {
      if (event.key === "Escape") {
        // 全屏时 Esc 交给浏览器退出全屏，不要顺带关掉弹窗
        if (document.fullscreenElement) return;
        onClose();
      }
      // 焦点在播放器上时方向键是拖动进度，不抢占为切换
      else if (event.target.closest?.("video")) return;
      else if (event.key === "ArrowLeft" && canPrev) onNavigate(-1);
      else if (event.key === "ArrowRight" && canNext) onNavigate(1);
    }
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose, canPrev, canNext, onNavigate]);

  async function startTranscode() {
    setPlayError(false);
    try {
      const s = await request(`/api/videos/${video.id}/transcode`, {
        method: "POST",
        body: "{}",
      });
      setTranscode(s);
    } catch (cause) {
      setTranscode({ status: "failed", error: cause.message, file_url: null });
    }
  }

  return (
    <div className="modal">
      <div className="modal-backdrop" onClick={onClose} />
      <div className="modal-body">
        <button className="modal-close" onClick={onClose} aria-label="关闭">✕</button>
        <h3>{video.name}</h3>
        <div className="modal-nav">
          <button
            type="button"
            className="nav-btn"
            onClick={() => onNavigate(-1)}
            disabled={!canPrev}
            aria-label="上一个"
          >‹</button>
          <button
            type="button"
            className="nav-btn"
            onClick={() => onNavigate(1)}
            disabled={!canNext}
            aria-label="下一个"
          >›</button>
          {position && <span className="nav-position">{position}</span>}
        </div>
        <video
          ref={videoRef}
          key={video.id}
          src={src}
          controls
          autoPlay
          playsInline
          onError={() => setPlayError(true)}
          onCanPlay={() => onReady?.()}
          onEnded={() => {
            // 播完再切：当前视频自然播放到结尾才切下一个
            if (autoPlay && canNext) onNavigate(1);
          }}
        />
        {preloadSources.map(({ id, url }) => (
          <PreloadVideo key={`preload-${id}`} url={url} />
        ))}
        <div className="modal-playbar">
          <button
            type="button"
            className={`auto-toggle ${autoPlay ? "active" : ""}`}
            onClick={() => onAutoPlayChange(!autoPlay)}
            aria-pressed={autoPlay}
          >
            {autoPlay ? "⏸ 停止自动播放" : "▶ 自动播放"}
          </button>
          <button
            type="button"
            className={`auto-toggle ${fullscreen ? "active" : ""}`}
            onClick={onToggleFullscreen}
            aria-pressed={fullscreen}
            title="全屏（切换下一个视频时保持全屏）"
          >
            {fullscreen ? "⤢ 退出全屏" : "⤢ 全屏"}
          </button>
          <select
            className="nav-mode"
            value={preloadAhead}
            onChange={(e) => onPreloadAheadChange(Number(e.target.value))}
            aria-label="向后预载数量"
            title="自动连播时向后预热的视频数"
          >
            {[1, 2, 3, 5].map((n) => (
              <option key={n} value={n}>预载 {n}</option>
            ))}
          </select>
          <select
            className="nav-mode"
            value={autoMode}
            onChange={(e) => onModeChange(e.target.value)}
            aria-label="播放模式"
            title="播放模式"
          >
            <option value="interval">固定间隔</option>
            <option value="end">播完再切</option>
          </select>
          {autoMode === "interval" && (
            <select
              className="nav-interval"
              value={autoInterval}
              onChange={(e) => onIntervalChange(Number(e.target.value))}
              aria-label="切换间隔（秒）"
              title="切换间隔（秒）"
            >
              {[2, 3, 5, 8, 10, 15, 20, 30, 60].map((s) => (
                <option key={s} value={s}>{s}s</option>
              ))}
            </select>
          )}
          {autoPlay && (
            <span className="playbar-hint">
              {!canNext
                ? "已是最后一个，自动停"
                : autoMode === "end"
                  ? "当前视频播完自动切下一个"
                  : `每 ${autoInterval}s 自动切到下一个`}
            </span>
          )}
        </div>
        {needsTranscode && (
          <div className="transcode-bar">
            {busy ? (
              <span>正在转码为浏览器可播的 MP4（H.264）…</span>
            ) : done ? null : (
              <button type="button" onClick={() => void startTranscode()}>
                转码为可播放 MP4
              </button>
            )}
            {transcode?.status === "failed" && (
              <span className="error" role="alert">转码失败:{transcode.error}</span>
            )}
          </div>
        )}
        <div className="preview-meta">
          {formatResolution(d.width, d.height)} · {d.codec || "—"} · {formatDuration(d.duration_ms)} ·{" "}
          {formatBytes(d.size_bytes)} · 帧率 {d.fps ? d.fps.toFixed(2) : "—"} · 码率{" "}
          {d.bitrate ? (d.bitrate / 1e6).toFixed(1) + " Mbps" : "—"}
          <br />
          路径：{d.relative_path}
          {done && "（正在播放转码后的 MP4 版本）"}
        </div>
      </div>
    </div>
  );
}

/* 隐藏的预加载视频：挂载或换源时显式 load()，真正把数据拉进浏览器缓存，
   切到对应视频时秒开。muted + 0×0 透明，不干扰当前播放、不抢焦点。 */
function PreloadVideo({ url }) {
  const ref = useRef(null);
  useEffect(() => {
    ref.current?.load();
  }, [url]);
  return (
    <video
      ref={ref}
      src={url}
      preload="auto"
      muted
      playsInline
      className="preload-video"
    />
  );
}

/* ---------------- 重复 ---------------- */

function Duplicates() {
  const [groups, setGroups] = useState([]);
  const [error, setError] = useState("");
  const [player, setPlayer] = useState(null); // { items: DuplicateItem[], index }

  const load = useCallback(async () => {
    setError("");
    try {
      const page = await request("/api/duplicates");
      setGroups(page.items ?? []);
    } catch (cause) {
      setError(cause.message);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  async function keep(hash, keepId) {
    try {
      await request(`/api/duplicates/${encodeURIComponent(hash)}/keep`, {
        method: "POST",
        body: JSON.stringify({ keep_id: keepId }),
      });
      await load();
    } catch (cause) {
      setError(cause.message);
    }
  }

  async function dismiss(hash) {
    try {
      await request(`/api/duplicates/${encodeURIComponent(hash)}/dismiss`, {
        method: "POST",
        body: "{}",
      });
      await load();
    } catch (cause) {
      setError(cause.message);
    }
  }

  const totalReclaim = groups.reduce((acc, g) => acc + g.size_bytes * (g.count - 1), 0);
  const totalItems = groups.reduce((acc, g) => acc + g.count, 0);

  return (
    <section className="panel">
      {error && <p className="error" role="alert">{error}</p>}
      {groups.length === 0 ? (
        <div className="callout">未发现内容重复的视频（基于 blake3 内容哈希）。</div>
      ) : (
        <>
          <div className="callout">
            共 <b>{groups.length}</b> 组重复，涉及 <b>{totalItems}</b> 条视频；应用清理后约可回收{" "}
            <b>{formatBytes(totalReclaim)}</b>。点击任意缩略图可<b>播放对比</b>，确认是否为同一段。
          </div>
          <div className="dup-list">
            {groups.map((g) => (
              <div key={g.content_hash} className="dup-group">
                <div className="dup-head">
                  <span>{g.count} 条 · {formatBytes(g.size_bytes)} 每条</span>
                  <button type="button" className="ghost" onClick={() => void dismiss(g.content_hash)}>
                    整组忽略
                  </button>
                </div>
                <div className="dup-hash">{g.content_hash}</div>
                <div className="dup-grid">
                  {g.items.map((it, i) => (
                    <div
                      key={it.id}
                      className="dup-card"
                      onClick={() => setPlayer({ items: g.items, index: i })}
                      title="点击播放对比"
                    >
                      {it.thumb_url ? (
                        <img
                          className="video-thumb-img"
                          src={it.thumb_url}
                          alt=""
                          loading="lazy"
                          onError={(e) => { e.currentTarget.style.display = "none"; }}
                        />
                      ) : (
                        <div className="video-thumb">▶</div>
                      )}
                      <div className="video-info">
                        <div className="name" title={it.relative_path}>{it.relative_path}</div>
                        <div className="meta">{formatBytes(it.size_bytes)}</div>
                      </div>
                      <button
                        type="button"
                        className="ghost dup-keep"
                        onClick={(e) => { e.stopPropagation(); void keep(g.content_hash, it.id); }}
                      >
                        保留这条
                      </button>
                    </div>
                  ))}
                </div>
              </div>
            ))}
          </div>
        </>
      )}
      {player && <DupPlayer player={player} onClose={() => setPlayer(null)} />}
    </section>
  );
}

/* 重复对比播放器：在同一重复组的多个副本间翻看，确认是否为同一段视频 */
function DupPlayer({ player, onClose }) {
  const [idx, setIdx] = useState(player.index);
  const items = player.items;
  const total = items.length;
  const current = items[idx];
  const canPrev = idx > 0;
  const canNext = idx < total - 1;

  useEffect(() => {
    function onKey(e) {
      if (e.key === "Escape") onClose();
      else if (e.key === "ArrowLeft") setIdx((i) => Math.max(0, i - 1));
      else if (e.key === "ArrowRight") setIdx((i) => Math.min(total - 1, i + 1));
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [total, onClose]);

  return (
    <div className="dup-player" onClick={onClose}>
      <div className="dup-player-inner" onClick={(e) => e.stopPropagation()}>
        <div className="dup-player-head">
          <span className="dup-player-pos">{idx + 1} / {total}</span>
          <span className="dup-player-path" title={current.relative_path}>{current.relative_path}</span>
          <span className="dup-player-sz">{formatBytes(current.size_bytes)}</span>
          <button type="button" className="ghost" onClick={onClose}>✕</button>
        </div>
        <video
          key={current.id}
          className="dup-player-video"
          src={current.file_url}
          controls
          autoPlay
          playsInline
        />
        <div className="dup-player-bar">
          <button
            type="button"
            className="nav-btn"
            onClick={() => setIdx((i) => Math.max(0, i - 1))}
            disabled={!canPrev}
          >‹ 上一个副本</button>
          <button
            type="button"
            className="nav-btn"
            onClick={() => setIdx((i) => Math.min(total - 1, i + 1))}
            disabled={!canNext}
          >下一个副本 ›</button>
        </div>
      </div>
    </div>
  );
}

/* ---------------- 扫描 ---------------- */

function ScanPanel() {
  const [tasks, setTasks] = useState([]);
  const [volumes, setVolumes] = useState([]);
  const [root, setRoot] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const pollRef = useRef(null);
  const folderRef = useRef(null);

  const load = useCallback(async () => {
    try {
      const page = await request("/api/scan?limit=50");
      setTasks(page.items ?? []);
    } catch (cause) {
      setError(cause.message);
    }
    try {
      setVolumes(await request("/api/volumes"));
    } catch {
      // 卷列表失败不阻塞
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  // 有任务在跑时轮询，完成后停止
  useEffect(() => {
    const hasRunning = tasks.some((t) => t.status === "running" || t.status === "pending");
    if (!hasRunning) {
      clearInterval(pollRef.current);
      return undefined;
    }
    pollRef.current = setInterval(() => void load(), 1500);
    return () => clearInterval(pollRef.current);
  }, [tasks, load]);

  async function startScan() {
    setBusy(true);
    setError("");
    try {
      const body = root.trim() ? { file: root.trim() } : {};
      await request("/api/scan", { method: "POST", body: JSON.stringify(body) });
      setRoot("");
      await load();
    } catch (cause) {
      setError(cause.message);
    } finally {
      setBusy(false);
    }
  }

  async function cancelScan(id) {
    setError("");
    try {
      await request(`/api/scan/${id}/cancel`, { method: "POST", body: "{}" });
      await load();
    } catch (cause) {
      setError(cause.message);
    }
  }

  async function deleteScan(task) {
    if (!window.confirm(`删除扫描任务 #${task.id}「${task.root}」？\n\n会一并删除该目录下已索引的视频记录（磁盘文件不受影响）。`)) return;
    setError("");
    try {
      const res = await request(`/api/scan/${task.id}`, { method: "DELETE" });
      if (res?.deleted_videos != null) {
        setError(`已删除扫描任务，并移除 ${res.deleted_videos} 条该目录下的视频索引。`);
      }
      await load();
    } catch (cause) {
      setError(cause.message);
    }
  }

  async function pickFolder(event) {
    const files = Array.from(event.target.files ?? []);
    event.target.value = "";
    if (files.length === 0) return;
    // 浏览器不暴露绝对路径，只能从各文件的 webkitRelativePath（相对于所选文件夹）
    // 推导文件夹名 = 所有文件路径公共目录前缀的最后一层。若所选文件夹顶层就有文件，
    // 公共前缀为空（如 "IMG_0001.jpg"），则拿不到文件夹名，浏览器限制无法恢复。
    const dirs = files
      .map((f) => (f.webkitRelativePath || "").split("/"))
      .filter((p) => p.length > 1)
      .map((p) => p.slice(0, -1));
    let common = dirs[0] ? [...dirs[0]] : [];
    for (const d of dirs.slice(1)) {
      let i = 0;
      while (i < common.length && i < d.length && common[i] === d[i]) i++;
      common = common.slice(0, i);
    }
    const name = common.length ? common[common.length - 1] : "";
    const base = root.trim();
    const reply = (msg) => {
      // 反查不到：保留用户已有的选择（不清空输入），明确提示无法自动定位。
      setError(msg);
    };
    if (!name) {
      reply(
        base
          ? `所选文件夹顶层就是文件，浏览器拿不到它的名字，无法自动定位。请在输入框中补全路径，如「${base}/PHOTO/...」或直接粘贴完整路径。`
          : `所选文件夹顶层就是文件，浏览器拿不到它的名字，无法自动定位。请用「选择磁盘」选挂载点后补全子路径，或直接粘贴完整路径。`,
      );
      return;
    }
    try {
      const res = await request("/api/scan/resolve", {
        method: "POST",
        body: JSON.stringify(base ? { name, base } : { name }),
      });
      if (res?.path) {
        setRoot(res.path);
        setError("");
        return;
      }
    } catch (cause) {
      setError(cause.message);
      return;
    }
    reply(
      base
        ? `无法在「${base}」内定位子目录「${name}」。请确认目录名，或直接粘贴完整路径。`
        : `无法定位所选文件夹「${name}」（不是 LIBRARY_ROOT 子目录，或同名目录在多个磁盘上）。` +
          `请从上方「选择磁盘」填入挂载点，或直接粘贴绝对路径。`,
    );
  }

  const runningTask = tasks.find((t) => t.status === "running" || t.status === "pending");

  return (
    <section className="panel">
      <div className="section-heading">
        <div>
          <h2>扫描任务</h2>
          <p>递归扫描视频目录并建立索引。目录可指定：挂载盘下拉 / 选子目录 / 手动填绝对路径。</p>
        </div>
      </div>

      {error && <p className="error" role="alert">{error}</p>}

      <div className="scan-form">
        <select
          className="volume-select"
          value=""
          onChange={(event) => {
            if (event.target.value) setRoot(event.target.value);
          }}
        >
          <option value="">选择磁盘 / 挂载点…</option>
          {volumes.map((v) => (
            <option key={v.path} value={v.path}>{v.label}（{v.path}）</option>
          ))}
        </select>
        <input
          ref={folderRef}
          type="file"
          webkitdirectory=""
          directory=""
          multiple
          className="hidden-folder-input"
          onChange={pickFolder}
        />
        <input
          type="text"
          value={root}
          onChange={(event) => setRoot(event.target.value)}
          placeholder="file：扫描目录（绝对路径，或相对 LIBRARY_ROOT）；留空扫 LIBRARY_ROOT"
          aria-label="扫描目录（file）"
        />
        <button type="button" className="secondary" onClick={() => folderRef.current?.click()}>
          选择子目录…
        </button>
        <button type="button" disabled={busy} onClick={() => void startScan()}>
          {busy ? "发起中…" : "开始扫描"}
        </button>
        <p className="muted scan-hint">
          目录可指定：上方「选择磁盘」填入挂载点绝对路径 / 点「选择子目录」在已填目录内选子目录 / 手动粘贴完整路径。
          浏览器拿不到所选文件夹的绝对路径，但系统会按目录名自动反查；若同名目录在多个磁盘上则需手动指定。
        </p>
      </div>

      {tasks.length === 0 ? (
        <p className="empty">还没有扫描任务。点击「开始扫描」扫描视频库。</p>
      ) : (
        <ul className="scan-list">
          {tasks.map((task) => {
            const pct = task.total_files > 0
              ? Math.min(100, Math.round((task.processed / task.total_files) * 100))
              : 0;
            return (
              <li key={task.id} className="scan-item">
                <div className="scan-head">
                  <strong title={task.root}>{task.root || "LIBRARY_ROOT"}</strong>
                  <span className={`badge ${scanStatusClass[task.status] ?? "badge-neutral"}`}>
                    {scanStatusLabel[task.status] ?? task.status}
                  </span>
                </div>
                <div className="progress">
                  <div className="progress-bar" style={{ width: `${pct}%` }} />
                </div>
                <div className="scan-meta">
                  <span>#{task.id}</span>
                  <span>{task.processed}/{task.total_files} 已处理</span>
                  <span>新增 {task.added}</span>
                  <span>重复 {task.duplicates}</span>
                  <span>失败 {task.failed}</span>
                  {(task.status === "running" || task.status === "pending") && (
                    <button type="button" className="link-btn" onClick={() => void cancelScan(task.id)}>取消</button>
                  )}
                  {["done", "failed", "cancelled"].includes(task.status) && (
                    <button type="button" className="link-btn danger" onClick={() => void deleteScan(task)}>删除</button>
                  )}
                </div>
                {task.error && <span className="doc-error">失败：{task.error}</span>}
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}

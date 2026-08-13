use std::net::SocketAddr;

use video_library::{AppState, Config, router};

#[tokio::main]
async fn main() {
    // 启动时加载 .env 文件（如果存在）
    dotenvy::dotenv().ok();

    let config = Config::from_env();

    // 安全护栏：未配置 `API_KEY` 时，禁止监听非回环地址（如 `0.0.0.0` / 局域网 IP），
    // 否则局域网内任何人都能读到全部视频的绝对路径、缩略图与原视频字节。
    // 设了密钥才允许对外暴露。确有需要时可设 `ALLOW_INSECURE_BIND=1` 跳过本检查（不推荐）。
    let is_loopback = matches!(config.host.as_str(), "127.0.0.1" | "::1" | "localhost");
    let allow_insecure = std::env::var("ALLOW_INSECURE_BIND")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes"))
        .unwrap_or(false);
    if !config.is_secured() && !is_loopback && !allow_insecure {
        eprintln!(
            "拒绝启动：未设置 API_KEY 却要监听非回环地址 `{}`（将暴露全部视频索引与原文件）。\n\
             \x20   请设置 API_KEY 后重试，或仅监听 localhost；\n\
             \x20   若确需对外暴露且知情风险，可设环境变量 ALLOW_INSECURE_BIND=1 跳过本检查。",
            config.host
        );
        std::process::exit(1);
    }

    let address = format!("{}:{}", config.host, config.port)
        .parse::<SocketAddr>()
        .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], config.port)));
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .expect("failed to bind TCP listener");

    println!("video-library listening on http://{address}");
    axum::serve(
        listener,
        router(AppState::new(config).await).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .expect("web server failed unexpectedly");
}

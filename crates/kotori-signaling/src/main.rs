//! Kotori Call シグナリングサーバー。
//!
//! 使い方: `kotori-signaling` （環境変数 PORT、既定 8080）
//! - `GET /healthz` … 死活確認
//! - `GET /ws`      … WebSocket。最初のメッセージで Join すること。
//!
//! 音声・映像はここを通らない（WebRTC P2P）。だから軽い。
//! 本番では HTTPS リバースプロキシ（Caddy 等）の後ろに置き、wss:// で公開すること。

#[tokio::main]
async fn main() {
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8080);
    let addr = format!("0.0.0.0:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("bind failed");
    eprintln!("kotori-signaling listening on {addr} (ws://{addr}/ws)");
    axum::serve(listener, kotori_signaling::router())
        .await
        .expect("server failed");
}

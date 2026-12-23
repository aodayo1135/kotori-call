//! Kotori Call シグナリングサーバー。
//!
//! 使い方: `kotori-signaling` （環境変数 PORT、既定 8080）
//! - `GET /healthz` … 死活確認
//! - `GET /ws`      … WebSocket。最初のメッセージで Join すること。
//!
//! 音声・映像はここを通らない（WebRTC P2P）。だから軽い。
//! 本番では HTTPS リバースプロキシ（Caddy 等）の後ろに置き、wss:// で公開すること。

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    response::IntoResponse,
    routing::get,
    Router,
};
use futures_util::{SinkExt, StreamExt};
use kotori_protocol::{ClientMessage, PeerId, RoomCode, ServerMessage};
use kotori_signaling::{JoinError, Rooms};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};

type SharedRooms = Arc<Mutex<Rooms>>;

#[tokio::main]
async fn main() {
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8080);
    let rooms: SharedRooms = Arc::new(Mutex::new(Rooms::new()));
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/ws", get(ws_handler))
        .with_state(rooms);
    let addr = format!("0.0.0.0:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("bind failed");
    eprintln!("kotori-signaling listening on {addr} (ws://{addr}/ws)");
    axum::serve(listener, app).await.expect("server failed");
}

async fn ws_handler(ws: WebSocketUpgrade, State(rooms): State<SharedRooms>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, rooms))
}

async fn handle_socket(socket: WebSocket, rooms: SharedRooms) {
    let (mut sender, mut receiver) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerMessage>();

    // サーバー→クライアント送信タスク
    let send_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let Ok(text) = serde_json::to_string(&msg) else {
                continue;
            };
            if sender.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });

    let mut joined: Option<(RoomCode, PeerId)> = None;
    let mut muted = false;
    let mut sharing = false;

    while let Some(Ok(Message::Text(text))) = receiver.next().await {
        let Ok(msg) = serde_json::from_str::<ClientMessage>(&text) else {
            let _ = tx.send(ServerMessage::Error {
                code: "bad_message".into(),
                message: "メッセージの形式が正しくありません".into(),
            });
            continue;
        };
        match msg {
            ClientMessage::Join { room, display_name } => {
                if joined.is_some() {
                    continue;
                }
                let result = rooms
                    .lock()
                    .await
                    .join(room.clone(), &display_name, tx.clone());
                match result {
                    Ok((peer_id, peers)) => {
                        let _ = tx.send(ServerMessage::Joined {
                            peer_id: peer_id.clone(),
                            room: room.clone(),
                            peers,
                        });
                        joined = Some((room, peer_id));
                    }
                    Err(JoinError::RoomFull) => {
                        let _ = tx.send(ServerMessage::Error {
                            code: "room_full".into(),
                            message: "部屋が満員です（最大8人）".into(),
                        });
                    }
                    Err(JoinError::InvalidName) => {
                        let _ = tx.send(ServerMessage::Error {
                            code: "invalid_name".into(),
                            message: "表示名は1〜32文字で入力してください".into(),
                        });
                    }
                }
            }
            ClientMessage::Signal { to, payload } => {
                if let Some((room, peer_id)) = &joined {
                    rooms.lock().await.relay(
                        room,
                        &to,
                        ServerMessage::Signal {
                            from: peer_id.clone(),
                            payload,
                        },
                    );
                }
            }
            ClientMessage::SetMute { muted: m } => {
                muted = m;
                if let Some((room, peer_id)) = &joined {
                    rooms.lock().await.set_state(room, peer_id, muted, sharing);
                }
            }
            ClientMessage::SetSharing { sharing: s } => {
                sharing = s;
                if let Some((room, peer_id)) = &joined {
                    rooms.lock().await.set_state(room, peer_id, muted, sharing);
                }
            }
            ClientMessage::Ping => {
                let _ = tx.send(ServerMessage::Pong);
            }
            ClientMessage::Leave => break,
        }
    }

    if let Some((room, peer_id)) = joined {
        rooms.lock().await.leave(&room, &peer_id);
    }
    send_task.abort();
}

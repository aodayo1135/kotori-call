//! シグナリングサーバーの部屋管理ロジック。
//! WebSocket の送受信（main.rs）と切り離してあり、単体テストできる。

use futures_util::{SinkExt, StreamExt};
use kotori_protocol::{
    validate_display_name, ClientMessage, PeerId, PeerInfo, RoomCode, ServerMessage,
    MAX_PEERS_PER_ROOM,
};
use std::collections::HashMap;
use tokio::sync::mpsc;

pub struct Peer {
    pub info: PeerInfo,
    pub tx: mpsc::UnboundedSender<ServerMessage>,
}

#[derive(Default)]
pub struct Rooms {
    rooms: HashMap<RoomCode, HashMap<PeerId, Peer>>,
    next_id: u64,
}

pub enum JoinError {
    RoomFull,
    InvalidName,
}

impl Rooms {
    pub fn new() -> Self {
        Self::default()
    }

    /// 部屋に参加させる。成功時は (自分のPeerId, 先行ピア一覧) を返し、
    /// 先行ピア全員へ PeerJoined を送る。
    pub fn join(
        &mut self,
        room: RoomCode,
        display_name: &str,
        tx: mpsc::UnboundedSender<ServerMessage>,
    ) -> Result<(PeerId, Vec<PeerInfo>), JoinError> {
        let display_name =
            validate_display_name(display_name).map_err(|_| JoinError::InvalidName)?;
        let peers = self.rooms.entry(room.clone()).or_default();
        if peers.len() >= MAX_PEERS_PER_ROOM {
            return Err(JoinError::RoomFull);
        }
        self.next_id += 1;
        let peer_id = format!("peer-{}", self.next_id);
        let info = PeerInfo {
            peer_id: peer_id.clone(),
            display_name,
            muted: false,
            sharing: false,
        };
        let existing: Vec<PeerInfo> = peers.values().map(|p| p.info.clone()).collect();
        for peer in peers.values() {
            let _ = peer
                .tx
                .send(ServerMessage::PeerJoined { peer: info.clone() });
        }
        peers.insert(peer_id.clone(), Peer { info, tx });
        Ok((peer_id, existing))
    }

    /// 部屋から退出させ、残りのピアへ PeerLeft を送る。空になった部屋は消す。
    pub fn leave(&mut self, room: &RoomCode, peer_id: &PeerId) {
        if let Some(peers) = self.rooms.get_mut(room) {
            peers.remove(peer_id);
            for peer in peers.values() {
                let _ = peer.tx.send(ServerMessage::PeerLeft {
                    peer_id: peer_id.clone(),
                });
            }
            if peers.is_empty() {
                self.rooms.remove(room);
            }
        }
    }

    /// 同じ部屋の特定ピアへだけメッセージを中継する。部屋外へは送れない。
    pub fn relay(&self, room: &RoomCode, to: &PeerId, msg: ServerMessage) -> bool {
        match self.rooms.get(room).and_then(|peers| peers.get(to)) {
            Some(peer) => peer.tx.send(msg).is_ok(),
            None => false,
        }
    }

    /// ミュート/共有状態を更新し、本人以外の全員へ知らせる。
    pub fn set_state(&mut self, room: &RoomCode, peer_id: &PeerId, muted: bool, sharing: bool) {
        if let Some(peers) = self.rooms.get_mut(room) {
            if let Some(me) = peers.get_mut(peer_id) {
                me.info.muted = muted;
                me.info.sharing = sharing;
            }
            for peer in peers.values() {
                if peer.info.peer_id != *peer_id {
                    let _ = peer.tx.send(ServerMessage::PeerState {
                        peer_id: peer_id.clone(),
                        muted,
                        sharing,
                    });
                }
            }
        }
    }

    pub fn room_count(&self) -> usize {
        self.rooms.len()
    }
}

/// WebSocket ルーター。main と統合テストの両方から使う。
pub fn router() -> axum::Router {
    use axum::routing::get;
    let rooms: SharedRooms = std::sync::Arc::new(tokio::sync::Mutex::new(Rooms::new()));
    axum::Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/ws", get(ws_handler))
        .with_state(rooms)
}

type SharedRooms = std::sync::Arc<tokio::sync::Mutex<Rooms>>;

/// アプリ内蔵ホスト用: `0.0.0.0:port` でシグナリングサーバーを起動する。
/// Windows アプリの「部屋を作る」が使う。bind に成功したらサーバータスクを
/// spawn して返す。既に誰か（自分の前回起動や別アプリ）が同じポートで
/// 待ち受けている場合は `AddrInUse` エラーになるので、呼び出し側は
/// その既存サーバーを再利用してよい。
pub async fn start_embedded(
    port: u16,
) -> std::io::Result<tokio::task::JoinHandle<std::io::Result<()>>> {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    Ok(tokio::spawn(async move {
        axum::serve(listener, router()).await
    }))
}

async fn ws_handler(
    ws: axum::extract::ws::WebSocketUpgrade,
    axum::extract::State(rooms): axum::extract::State<SharedRooms>,
) -> impl axum::response::IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, rooms))
}

async fn handle_socket(socket: axum::extract::ws::WebSocket, rooms: SharedRooms) {
    let (mut sender, mut receiver) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerMessage>();

    // サーバー→クライアント送信タスク
    let send_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let Ok(text) = serde_json::to_string(&msg) else {
                continue;
            };
            if sender
                .send(axum::extract::ws::Message::Text(text.into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let mut joined: Option<(RoomCode, PeerId)> = None;
    let mut muted = false;
    let mut sharing = false;

    while let Some(Ok(axum::extract::ws::Message::Text(text))) = receiver.next().await {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn join(rooms: &mut Rooms, name: &str) -> (PeerId, mpsc::UnboundedReceiver<ServerMessage>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (id, _) = rooms
            .join(RoomCode::parse("KOTORI").unwrap(), name, tx)
            .ok()
            .unwrap();
        (id, rx)
    }

    #[tokio::test]
    async fn second_peer_sees_first_and_first_is_notified() {
        let mut rooms = Rooms::new();
        let (_id1, mut rx1) = join(&mut rooms, "あお");
        let (tx2, _rx2) = mpsc::unbounded_channel();
        let (_id2, existing) = rooms
            .join(RoomCode::parse("KOTORI").unwrap(), "友達", tx2)
            .ok()
            .unwrap();
        assert_eq!(existing.len(), 1);
        assert_eq!(existing[0].display_name, "あお");
        match rx1.recv().await.unwrap() {
            ServerMessage::PeerJoined { peer } => assert_eq!(peer.display_name, "友達"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn leave_notifies_and_cleans_up_room() {
        let mut rooms = Rooms::new();
        let (id1, _rx1) = join(&mut rooms, "あお");
        let (_id2, mut rx2) = join(&mut rooms, "友達");
        rooms.leave(&RoomCode::parse("KOTORI").unwrap(), &id1);
        match rx2.recv().await.unwrap() {
            ServerMessage::PeerLeft { peer_id } => assert_eq!(peer_id, id1),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(rooms.room_count(), 1);
    }

    #[tokio::test]
    async fn embedded_server_second_start_is_addr_in_use() {
        // 空きポートを1つ確保してから内蔵サーバーを2回起動する
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let first = start_embedded(port).await.unwrap();
        let second = start_embedded(port).await;
        assert_eq!(
            second.unwrap_err().kind(),
            std::io::ErrorKind::AddrInUse,
            "2回目は再利用判定できるよう AddrInUse になること"
        );
        first.abort();
    }

    #[test]
    fn room_full_is_rejected() {
        let mut rooms = Rooms::new();
        for i in 0..MAX_PEERS_PER_ROOM {
            let (tx, _rx) = mpsc::unbounded_channel();
            assert!(rooms
                .join(RoomCode::parse("KOTORI").unwrap(), &format!("p{i}"), tx)
                .is_ok());
        }
        let (tx, _rx) = mpsc::unbounded_channel();
        assert!(matches!(
            rooms.join(RoomCode::parse("KOTORI").unwrap(), "over", tx),
            Err(JoinError::RoomFull)
        ));
    }
}

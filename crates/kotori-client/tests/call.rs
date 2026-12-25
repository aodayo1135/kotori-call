//! 実シグナリングサーバー + 実WebRTC で2クライアントの通話・画面共有を実証する。

use std::time::Duration;

use kotori_client::{join_room, CallConfig, CallEvent};
use kotori_core::ScreenShareProfile;

async fn start_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, kotori_signaling::router())
            .await
            .unwrap();
    });
    format!("ws://{addr}/ws")
}

fn local_config() -> CallConfig {
    // ローカルテストでは STUN 不要（host candidate でつながる）
    CallConfig {
        ice_servers: vec![],
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_clients_join_and_relay_signaling() {
    let url = start_server().await;
    let mut a = join_room(&url, "KOTORI", "あお", local_config())
        .await
        .unwrap();
    assert!(a.peers.is_empty());

    let b = join_room(&url, "KOTORI", "友達", local_config())
        .await
        .unwrap();
    assert_eq!(b.peers.len(), 1);
    assert_eq!(b.peers[0].display_name, "あお");

    // A 側に PeerJoined が届く
    let mut saw_joined = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !saw_joined {
        if let Ok(Some(CallEvent::PeerJoined(peer))) =
            tokio::time::timeout(Duration::from_millis(500), a.events.recv()).await
        {
            assert_eq!(peer.display_name, "友達");
            saw_joined = true;
        }
    }
    assert!(saw_joined, "PeerJoined が届かなかった");

    // ミュート状態が相手へ伝わる
    b.set_muted(true);
    let mut saw_state = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !saw_state {
        if let Ok(Some(CallEvent::PeerState(peer))) =
            tokio::time::timeout(Duration::from_millis(500), a.events.recv()).await
        {
            assert!(peer.muted);
            saw_state = true;
        }
    }
    assert!(saw_state, "PeerState が届かなかった");

    b.leave();
    a.leave();
}

#[tokio::test(flavor = "multi_thread")]
async fn voice_and_screen_flow_between_peers() {
    // WebRTC は UDP が必須。UDP 送信が禁止されたサンドボックスでは
    // 実証できないため明示的にスキップする（GitHub Actions では実行される）。
    let udp_ok = std::net::UdpSocket::bind("127.0.0.1:0")
        .and_then(|s| s.send_to(b"ping", "127.0.0.1:9"))
        .is_ok();
    if !udp_ok {
        eprintln!("SKIP: UDP が使えない環境のため WebRTC メディアテストを省略");
        return;
    }
    let url = start_server().await;
    let mut a = join_room(&url, "VOICE1", "あお", local_config())
        .await
        .unwrap();
    let b = join_room(&url, "VOICE1", "友達", local_config())
        .await
        .unwrap();

    // B が画面共有を開始し、音声と画面を送り続ける
    b.set_sharing(true, ScreenShareProfile::HD_60);
    let (w, h) = (640u32, 360u32);
    let mut frame = vec![0u8; (w * h * 4) as usize];
    for px in frame.chunks_exact_mut(4) {
        px.copy_from_slice(&[40, 160, 90, 255]);
    }
    let sender = tokio::spawn(async move {
        let b = b;
        for i in 0..1500 {
            // 440Hz サイン波 20ms
            let pcm: Vec<i16> = (0..960)
                .map(|n| {
                    (((i * 960 + n) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin()
                        * 12_000.0) as i16
                })
                .collect();
            b.send_audio_pcm(pcm);
            b.send_screen_bgra(frame.clone(), w, h);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        b
    });

    let mut decoder = kotori_client::media::H264Decoder::new().unwrap();
    let mut got_audio = false;
    let mut got_video = false;
    let mut seen: Vec<String> = Vec::new();
    let mut video_events = 0usize;
    let mut video_bytes = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline && !(got_audio && got_video) {
        match tokio::time::timeout(Duration::from_millis(500), a.events.recv()).await {
            Ok(Some(CallEvent::RemoteAudio { pcm, .. })) => {
                if pcm.iter().any(|s| s.abs() > 500) {
                    got_audio = true;
                }
            }
            Ok(Some(CallEvent::RemoteVideo { annexb, .. })) => {
                video_events += 1;
                video_bytes += annexb.len();
                if annexb.len() > 10 && decoder.decode_rgba(&annexb).is_some() {
                    got_video = true;
                }
            }
            Ok(Some(other)) => seen.push(format!("{other:?}")),
            _ => {}
        }
    }
    if !(got_audio && got_video) {
        eprintln!(
            "::error::media test got_audio={got_audio} got_video={got_video} video_events={video_events} video_bytes={video_bytes} events={seen:?}"
        );
    }
    let b = sender.await.unwrap();
    assert!(got_audio, "相手の音声が届かなかった");
    assert!(got_video, "相手の画面（デコード可能なH.264）が届かなかった");
    b.leave();
    a.leave();
}

#[tokio::test(flavor = "multi_thread")]
async fn client_reconnects_after_connection_drops() {
    // TCPプロキシ越しに接続し、プロキシを落として回線断を再現する。
    // （サーバータスクをabortしても既存WS接続は残るため）
    let url = start_server().await;
    let server_addr: std::net::SocketAddr = url
        .trim_start_matches("ws://")
        .trim_end_matches("/ws")
        .parse()
        .unwrap();
    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let conn_handles: std::sync::Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>> =
        Default::default();
    let handles = conn_handles.clone();
    let accept_task = tokio::spawn(async move {
        while let Ok((mut inbound, _)) = proxy_listener.accept().await {
            let task = tokio::spawn(async move {
                if let Ok(mut outbound) = tokio::net::TcpStream::connect(server_addr).await {
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                }
            });
            handles.lock().unwrap().push(task.abort_handle());
        }
    });

    let proxy_url = format!("ws://{proxy_addr}/ws");
    let mut a = join_room(&proxy_url, "RECON1", "あお", local_config())
        .await
        .unwrap();
    while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(100), a.events.recv()).await
    {
    }

    // 回線断: プロキシの受付も既存接続も全部落とす
    accept_task.abort();
    for handle in conn_handles.lock().unwrap().drain(..) {
        handle.abort();
    }
    // 再接続先として同じポートでプロキシを立て直す
    tokio::time::sleep(Duration::from_millis(300)).await;
    let proxy_listener = tokio::net::TcpListener::bind(proxy_addr).await.unwrap();
    let accept_task2 = tokio::spawn(async move {
        while let Ok((mut inbound, _)) = proxy_listener.accept().await {
            tokio::spawn(async move {
                if let Ok(mut outbound) = tokio::net::TcpStream::connect(server_addr).await {
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                }
            });
        }
    });

    let mut saw_reconnecting = false;
    let mut rejoined = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline && !rejoined {
        match tokio::time::timeout(Duration::from_millis(500), a.events.recv()).await {
            Ok(Some(CallEvent::Reconnecting { .. })) => saw_reconnecting = true,
            Ok(Some(CallEvent::Joined { .. })) => rejoined = true,
            _ => {}
        }
    }
    assert!(saw_reconnecting, "Reconnecting が届かなかった");
    assert!(rejoined, "回線断の後に再入室できなかった");
    a.leave();
    accept_task2.abort();
}

/// ログイン不要モード（公開 MQTT ブローカー）への実接続テスト。
/// 外部ネットワークが塞がれた環境では明示的にスキップする（CIでは実行される）。
#[tokio::test(flavor = "multi_thread")]
async fn public_mqtt_two_clients_join() {
    let code = kotori_protocol::RoomCode::generate_secret();
    let url = kotori_protocol::PUBLIC_SIGNALING_URL;
    let mut a = match join_room(url, code.as_str(), "あお", local_config()).await {
        Ok(a) => a,
        Err(e) => {
            eprintln!("SKIP: 公開ブローカーへ接続できない環境のため省略: {e}");
            return;
        }
    };
    assert!(a.peers.is_empty());
    let b = join_room(url, code.as_str(), "友達", local_config())
        .await
        .unwrap();
    // retained presence の到達タイミング次第で入室時点の一覧は空のこともある。
    // 大事なのは相手に PeerJoined が届くこと。
    if !b.peers.is_empty() {
        assert_eq!(b.peers[0].display_name, "あお");
    }

    let mut saw_joined = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline && !saw_joined {
        if let Ok(Some(CallEvent::PeerJoined(peer))) =
            tokio::time::timeout(Duration::from_millis(500), a.events.recv()).await
        {
            assert_eq!(peer.display_name, "友達");
            saw_joined = true;
        }
    }
    if !saw_joined {
        println!(
            "::error::public mqtt: PeerJoined not received (b.peers={})",
            b.peers.len()
        );
    }
    assert!(saw_joined, "公開ブローカー経由で PeerJoined が届かなかった");
    b.leave();
    a.leave();
    tokio::time::sleep(Duration::from_millis(500)).await;
}

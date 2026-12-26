//! 画面共有テスト用ピア: ログイン不要MQTTで部屋を作り、テスト画面を共有し続ける。
//! 受信した相手の画面はPPMで保存し、イベントを標準出力へ出す。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kotori_client::{join_room, CallConfig, CallEvent};
use kotori_core::ScreenShareProfile;
use kotori_protocol::{Invite, RoomCode, PUBLIC_SIGNALING_URL};

const W: u32 = 1280;
const H: u32 = 720;

// 5x7 ビットマップフォント（必要な文字だけ）
fn glyph(c: char) -> [&'static str; 7] {
    match c {
        'A' => [
            ".###.", "#...#", "#...#", "#####", "#...#", "#...#", "#...#",
        ],
        'C' => [
            ".####", "#....", "#....", "#....", "#....", "#....", ".####",
        ],
        'E' => [
            "#####", "#....", "#....", "####.", "#....", "#....", "#####",
        ],
        'F' => [
            "#####", "#....", "#....", "####.", "#....", "#....", "#....",
        ],
        'I' => [
            ".###.", "..#..", "..#..", "..#..", "..#..", "..#..", ".###.",
        ],
        'K' => [
            "#...#", "#..#.", "#.#..", "##...", "#.#..", "#..#.", "#...#",
        ],
        'L' => [
            "#....", "#....", "#....", "#....", "#....", "#....", "#####",
        ],
        'M' => [
            "#...#", "##.##", "#.#.#", "#.#.#", "#...#", "#...#", "#...#",
        ],
        'O' => [
            ".###.", "#...#", "#...#", "#...#", "#...#", "#...#", ".###.",
        ],
        'R' => [
            "####.", "#...#", "#...#", "####.", "#.#..", "#..#.", "#...#",
        ],
        'S' => [
            ".####", "#....", "#....", ".###.", "....#", "....#", "####.",
        ],
        'T' => [
            "#####", "..#..", "..#..", "..#..", "..#..", "..#..", "..#..",
        ],
        '0' => [
            ".###.", "#..##", "#.#.#", "##..#", "#...#", "#...#", ".###.",
        ],
        '1' => [
            "..#..", ".##..", "..#..", "..#..", "..#..", "..#..", ".###.",
        ],
        '2' => [
            ".###.", "#...#", "....#", "...#.", "..#..", ".#...", "#####",
        ],
        '3' => [
            "#####", "...#.", "..#..", "...#.", "....#", "#...#", ".###.",
        ],
        '4' => [
            "...#.", "..##.", ".#.#.", "#..#.", "#####", "...#.", "...#.",
        ],
        '5' => [
            "#####", "#....", "####.", "....#", "....#", "#...#", ".###.",
        ],
        '6' => [
            ".###.", "#....", "#....", "####.", "#...#", "#...#", ".###.",
        ],
        '7' => [
            "#####", "....#", "...#.", "..#..", "..#..", "..#..", "..#..",
        ],
        '8' => [
            ".###.", "#...#", "#...#", ".###.", "#...#", "#...#", ".###.",
        ],
        '9' => [
            ".###.", "#...#", "#...#", ".####", "....#", "....#", ".###.",
        ],
        ':' => [
            ".....", "..#..", "..#..", ".....", "..#..", "..#..", ".....",
        ],
        '-' => [
            ".....", ".....", ".....", "#####", ".....", ".....", ".....",
        ],
        _ => [
            ".....", ".....", ".....", ".....", ".....", ".....", ".....",
        ],
    }
}

fn px(frame: &mut [u8], x: u32, y: u32, bgr: [u8; 3]) {
    if x < W && y < H {
        let i = ((y * W + x) * 4) as usize;
        frame[i] = bgr[0];
        frame[i + 1] = bgr[1];
        frame[i + 2] = bgr[2];
        frame[i + 3] = 255;
    }
}

fn rect(frame: &mut [u8], x: u32, y: u32, w: u32, h: u32, bgr: [u8; 3]) {
    for yy in y..(y + h).min(H) {
        for xx in x..(x + w).min(W) {
            px(frame, xx, yy, bgr);
        }
    }
}

fn text(frame: &mut [u8], x: u32, y: u32, s: &str, scale: u32, bgr: [u8; 3]) {
    let mut cx = x;
    for c in s.chars() {
        let g = glyph(c.to_ascii_uppercase());
        for (row, line) in g.iter().enumerate() {
            for (col, ch) in line.chars().enumerate() {
                if ch == '#' {
                    rect(
                        frame,
                        cx + col as u32 * scale,
                        y + row as u32 * scale,
                        scale,
                        scale,
                        bgr,
                    );
                }
            }
        }
        cx += 6 * scale;
    }
}

fn make_frame(n: u64) -> Vec<u8> {
    // 生成り背景 #FAF6EE (BGR)
    let mut frame = vec![0u8; (W * H * 4) as usize];
    for p in frame.chunks_exact_mut(4) {
        p.copy_from_slice(&[238, 246, 250, 255]);
    }
    // 上部カラーバー
    let colors: [[u8; 3]; 6] = [
        [60, 60, 220],
        [40, 160, 240],
        [60, 200, 60],
        [200, 180, 40],
        [220, 120, 40],
        [180, 60, 180],
    ];
    for (i, c) in colors.iter().enumerate() {
        rect(&mut frame, i as u32 * (W / 6), 0, W / 6 + 1, 60, *c);
    }
    // 動く四角（葉っぱの緑 #5F7A5E -> BGR 94,122,95）
    let t = (n % 240) as i64;
    let bx = if t < 120 { t * 8 } else { (240 - t) * 8 } as u32 + 60;
    rect(&mut frame, bx, 480, 140, 140, [94, 122, 95]);
    // 動く丸っぽい四角（茶）
    let cy = 300 + ((n * 3) % 160) as u32;
    rect(&mut frame, 1050, cy, 90, 90, [60, 90, 140]);

    let ink = [40, 40, 40];
    text(&mut frame, 80, 110, "KOTORI CALL", 14, ink);
    text(&mut frame, 80, 240, "TEST", 14, [94, 122, 95]);
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let jst = secs + 9 * 3600;
    let clock = format!(
        "{:02}:{:02}:{:02}",
        (jst / 3600) % 24,
        (jst / 60) % 60,
        jst % 60
    );
    text(&mut frame, 80, 380, &format!("FRAME {n}"), 8, ink);
    text(&mut frame, 700, 380, &clock, 8, ink);
    frame
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let out_dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/kotori-test-peer".into());
    std::fs::create_dir_all(&out_dir).ok();

    let code = std::env::var("KOTORI_ROOM_CODE")
        .ok()
        .and_then(|v| RoomCode::parse(&v).ok())
        .unwrap_or_else(RoomCode::generate_secret);
    let invite = Invite {
        server_url: PUBLIC_SIGNALING_URL.into(),
        room_code: code.clone(),
    };
    println!("INVITE: {}", invite.to_text());
    println!("CODE: {code}");

    let signaling_url =
        std::env::var("KOTORI_SIGNALING_URL").unwrap_or_else(|_| PUBLIC_SIGNALING_URL.into());
    println!("SIGNALING_URL: {signaling_url}");
    // KOTORI_ICE_SERVERS=url1,url2 で上書き。TURN 認証は
    // KOTORI_TURN_USERNAME / KOTORI_TURN_CREDENTIAL で渡せる。
    let ice_servers = match std::env::var("KOTORI_ICE_SERVERS") {
        Ok(v) => vec![kotori_client::ice::IceServer {
            urls: v.split(',').map(|s| s.trim().to_string()).collect(),
            username: std::env::var("KOTORI_TURN_USERNAME").unwrap_or_default(),
            credential: std::env::var("KOTORI_TURN_CREDENTIAL").unwrap_or_default(),
        }],
        Err(_) => CallConfig::default().ice_servers,
    };
    println!(
        "ICE_SERVERS: {:?}",
        ice_servers.iter().map(|s| &s.urls).collect::<Vec<_>>()
    );
    let mut handle = match join_room(
        &signaling_url,
        code.as_str(),
        "Museテスト",
        CallConfig {
            ice_servers,
            ..Default::default()
        },
    )
    .await
    {
        Ok(h) => h,
        Err(e) => {
            println!("JOIN_FAILED: {e}");
            std::process::exit(1);
        }
    };
    println!(
        "JOINED peer_id={:?} peers={}",
        handle.peer_id,
        handle.peers.len()
    );
    handle.set_muted(true);
    handle.set_sharing(true, ScreenShareProfile::HD_60);
    println!("SHARING_STARTED");

    let mut decoder = kotori_client::media::H264Decoder::new().ok();
    let mut frame_n: u64 = 0;
    let mut remote_frames: u64 = 0;
    let mut remote_audio: u64 = 0;
    let mut saved = 0u32;
    let mut tick = tokio::time::interval(Duration::from_millis(33));
    let start = std::time::Instant::now();

    loop {
        tokio::select! {
            _ = tick.tick() => {
                frame_n += 1;
                handle.send_screen_bgra(make_frame(frame_n), W, H);
                // 無音PCM（ミュート済みだが経路維持用）
                handle.send_audio_pcm(vec![0i16; 960]);
                if frame_n % 300 == 0 {
                    println!("STATUS uptime={}s sent_frames={} remote_frames={} remote_audio_chunks={}",
                        start.elapsed().as_secs(), frame_n, remote_frames, remote_audio);
                }
            }
            ev = handle.events.recv() => {
                match ev {
                    Some(CallEvent::RemoteVideo { from, annexb }) => {
                        remote_frames += 1;
                        if remote_frames % 60 == 1 {
                            println!("REMOTE_VIDEO from={from:?} count={remote_frames} bytes={}", annexb.len());
                        }
                        if let Some(dec) = decoder.as_mut() {
                            if let Some((w, h, rgba)) = dec.decode_rgba(&annexb) {
                                if saved < 20 && remote_frames % 30 == 1 {
                                    saved += 1;
                                    let path = format!("{out_dir}/remote-{saved:03}.ppm");
                                    let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
                                    for p in rgba.chunks_exact(4) {
                                        ppm.extend_from_slice(&[p[0], p[1], p[2]]);
                                    }
                                    if std::fs::write(&path, ppm).is_ok() {
                                        println!("REMOTE_FRAME_SAVED {path} {w}x{h}");
                                    }
                                }
                            }
                        }
                    }
                    Some(CallEvent::RemoteAudio { pcm, .. }) => {
                        remote_audio += 1;
                        if remote_audio % 250 == 1 {
                            let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
                            println!("REMOTE_AUDIO count={remote_audio} peak={peak}");
                        }
                    }
                    Some(other) => println!("EVENT {other:?}"),
                    None => { println!("EVENTS_CLOSED"); break; }
                }
            }
        }
    }
}

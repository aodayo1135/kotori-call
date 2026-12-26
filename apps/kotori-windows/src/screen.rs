//! 画面キャプチャ（scrap、feature `screen`）。
//! プロファイルの fps（最大60）で間引いて BGRA フレームを送る。
//!
//! 静止画面対策: DXGI は画面が変わらないとフレームを返さない
//! （WouldBlock）ため、そのままだと後から入った相手に何も届かない。
//! 最後に送ったフレームを保持し、再送要求（新規ピア接続時）や
//! カーソル移動時にそのフレームを送り直す。キーフレーム化自体は
//! 通話側（main.rs）がエンコーダ再生成で強制する。

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

/// 画面フレーム1枚（取得時点の共有セッション世代, BGRA, 幅, 高さ）。
/// 世代が合わないフレームは受け側で捨てる（退出前の画面が再入室後に
/// 遅れて届かないため）。BGRA は静止画面の再送用キャッシュと共有する
/// ため Arc（コピーは実際に送る分だけ受け側で行う）。
pub type ScreenFrame = (u64, Arc<Vec<u8>>, u32, u32);

/// フレームを上限付きキューへブロックせず渡した結果。
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "screen"), allow(dead_code))]
pub enum OfferResult {
    Queued,
    /// キュー満杯。BGRAは大きいので古いフレームを溜めず、この分を捨てる。
    DroppedFull,
    /// 受け側が閉じている（共有終了）。キャプチャを止める合図。
    Disconnected,
}

#[cfg_attr(not(feature = "screen"), allow(dead_code))]
pub fn offer_frame(tx: &SyncSender<ScreenFrame>, frame: ScreenFrame) -> OfferResult {
    match tx.try_send(frame) {
        Ok(()) => OfferResult::Queued,
        Err(TrySendError::Full(_)) => OfferResult::DroppedFull,
        Err(TrySendError::Disconnected(_)) => OfferResult::Disconnected,
    }
}

/// 選択できるモニタ1台分（UI表示用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayInfo {
    /// `Display::all()` の並び順（0 が従来の既定）。
    pub index: usize,
    pub width: u32,
    pub height: u32,
}

/// 接続中のモニタ一覧。feature 無効時・取得失敗時は空（UIは選択欄を出さない）。
#[cfg(feature = "screen")]
pub fn list_displays() -> Vec<DisplayInfo> {
    scrap::Display::all()
        .map(|displays| {
            displays
                .iter()
                .enumerate()
                .map(|(index, d)| DisplayInfo {
                    index,
                    width: d.width() as u32,
                    height: d.height() as u32,
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(not(feature = "screen"))]
pub fn list_displays() -> Vec<DisplayInfo> {
    Vec::new()
}

/// カーソル矢印のビットマップ（X=黒い縁、O=白い中身、.=透明）。
/// DXGI のデスクトップ複製はカーソルを含まないため自分で描く。
#[cfg_attr(not(feature = "screen"), allow(dead_code))]
const CURSOR_BITMAP: &[&str] = &[
    "X...........",
    "XX..........",
    "XOX.........",
    "XOOX........",
    "XOOOX.......",
    "XOOOOX......",
    "XOOOOOX.....",
    "XOOOOOOX....",
    "XOOOOOOOX...",
    "XOOOOOOOOX..",
    "XOOOOOOOOOX.",
    "XOOOOOOXXXXX",
    "XOOXOOX.....",
    "XOX.XOOX....",
    "XX..XOOX....",
    "X....XOOX...",
    ".....XOOX...",
    "......XOX...",
    "......XX....",
];

/// BGRA フレームへカーソル矢印を描く（左上が (x, y)、画面外は切り取る）。
#[cfg_attr(not(feature = "screen"), allow(dead_code))]
pub fn draw_cursor(bgra: &mut [u8], width: u32, height: u32, x: i32, y: i32) {
    for (row, line) in CURSOR_BITMAP.iter().enumerate() {
        let py = y + row as i32;
        if py < 0 || py >= height as i32 {
            continue;
        }
        for (col, ch) in line.bytes().enumerate() {
            let px = x + col as i32;
            if px < 0 || px >= width as i32 {
                continue;
            }
            let pixel: [u8; 4] = match ch {
                b'X' => [0, 0, 0, 255],
                b'O' => [255, 255, 255, 255],
                _ => continue,
            };
            let i = (py as usize * width as usize + px as usize) * 4;
            if i + 4 <= bgra.len() {
                bgra[i..i + 4].copy_from_slice(&pixel);
            }
        }
    }
}

/// モニタ矩形（左, 上, 右, 下）の一覧から、幅・高さが一致する
/// `occurrence` 番目（同寸法モニタの中での順番）の左上座標を選ぶ。
/// scrap はモニタの配置座標を公開しないため、カーソル座標の
/// 変換用に Win32 の列挙結果と寸法で突き合わせる。
#[cfg_attr(not(all(feature = "screen", windows)), allow(dead_code))]
pub fn pick_monitor_origin(
    rects: &[(i32, i32, i32, i32)],
    width: u32,
    height: u32,
    occurrence: usize,
) -> (i32, i32) {
    let matching: Vec<&(i32, i32, i32, i32)> = rects
        .iter()
        .filter(|(l, t, r, b)| (r - l) as u32 == width && (b - t) as u32 == height)
        .collect();
    match matching.get(occurrence).or_else(|| matching.first()) {
        Some((l, t, _, _)) => (*l, *t),
        None => (0, 0),
    }
}

#[cfg(all(feature = "screen", windows))]
mod win32 {
    //! カーソル位置とモニタ矩形の取得（追加依存なしの最小 FFI）。

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    type MonitorEnumProc =
        unsafe extern "system" fn(monitor: isize, hdc: isize, rect: *mut Rect, data: isize) -> i32;

    extern "system" {
        fn GetCursorPos(point: *mut Point) -> i32;
        fn EnumDisplayMonitors(
            hdc: isize,
            clip: *const Rect,
            callback: MonitorEnumProc,
            data: isize,
        ) -> i32;
    }

    /// カーソルの画面座標（仮想スクリーン基準）。取れなければ None。
    pub fn cursor_pos() -> Option<(i32, i32)> {
        let mut point = Point::default();
        // SAFETY: point は有効な書き込み先。失敗時は 0 が返る。
        if unsafe { GetCursorPos(&mut point) } != 0 {
            Some((point.x, point.y))
        } else {
            None
        }
    }

    unsafe extern "system" fn collect_rect(
        _monitor: isize,
        _hdc: isize,
        rect: *mut Rect,
        data: isize,
    ) -> i32 {
        // SAFETY: data は呼び側が渡した Vec へのポインタで、列挙中だけ有効。
        let rects = unsafe { &mut *(data as *mut Vec<(i32, i32, i32, i32)>) };
        if !rect.is_null() {
            // SAFETY: rect は OS が渡す有効な矩形。
            let r = unsafe { *rect };
            rects.push((r.left, r.top, r.right, r.bottom));
        }
        1 // 列挙を続ける
    }

    /// 全モニタの矩形（左, 上, 右, 下）。
    pub fn monitor_rects() -> Vec<(i32, i32, i32, i32)> {
        let mut rects: Vec<(i32, i32, i32, i32)> = Vec::new();
        // SAFETY: callback と data（rects へのポインタ）は呼び出し中だけ使われる。
        unsafe {
            EnumDisplayMonitors(
                0,
                std::ptr::null(),
                collect_rect,
                &mut rects as *mut _ as isize,
            );
        }
        rects
    }
}

/// カーソル位置（共有モニタ内の相対座標）。モニタ外・取得不可なら None。
#[cfg(all(feature = "screen", windows))]
fn cursor_in_display(origin: (i32, i32), width: u32, height: u32) -> Option<(i32, i32)> {
    let (cx, cy) = win32::cursor_pos()?;
    let (x, y) = (cx - origin.0, cy - origin.1);
    if x >= 0 && y >= 0 && x < width as i32 && y < height as i32 {
        Some((x, y))
    } else {
        None
    }
}

#[cfg(all(feature = "screen", not(windows)))]
fn cursor_in_display(_origin: (i32, i32), _width: u32, _height: u32) -> Option<(i32, i32)> {
    None
}

#[cfg(feature = "screen")]
use std::time::{Duration, Instant};

pub struct ScreenCapture {
    stop: Arc<AtomicBool>,
    fps: Arc<AtomicU32>,
    /// 実際に送れたフレーム数（共有が本当に動いているかUIで確認するため）。
    frames_sent: Arc<AtomicU64>,
    /// キャプチャ途中で止まった理由。
    error: Arc<Mutex<Option<String>>>,
}

impl ScreenCapture {
    pub fn set_fps(&self, fps: u32) {
        self.fps.store(fps.clamp(1, 60), Ordering::Relaxed);
    }
    pub fn frames_sent(&self) -> u64 {
        self.frames_sent.load(Ordering::Relaxed)
    }
    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|e| e.clone())
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// キャプチャ開始の引数一式。
#[cfg_attr(not(feature = "screen"), allow(dead_code))]
pub struct CaptureRequest {
    pub tx: SyncSender<ScreenFrame>,
    pub fps: u32,
    pub epoch: Arc<AtomicU64>,
    /// 共有するモニタ（`list_displays` の index。範囲外なら先頭へ戻す）。
    pub display_index: usize,
    /// 静止画面の再送要求フラグ（通話側と共有。立てると保持フレームを送り直す）。
    pub resend: Arc<AtomicBool>,
}

#[cfg(feature = "screen")]
fn open_capturer(display_index: usize) -> Result<(scrap::Capturer, u32, u32, (i32, i32)), String> {
    let displays = scrap::Display::all().map_err(|e| format!("画面を取得できませんでした: {e}"))?;
    if displays.is_empty() {
        return Err("画面を取得できませんでした: モニタが見つかりません".into());
    }
    let index = if display_index < displays.len() {
        display_index
    } else {
        0
    };
    let (width, height) = (
        displays[index].width() as u32,
        displays[index].height() as u32,
    );
    // 同寸法モニタの中での順番（カーソル座標の突き合わせ用）。
    let occurrence = displays[..index]
        .iter()
        .filter(|d| d.width() as u32 == width && d.height() as u32 == height)
        .count();
    #[cfg(windows)]
    let origin = pick_monitor_origin(&win32::monitor_rects(), width, height, occurrence);
    #[cfg(not(windows))]
    let origin = {
        let _ = occurrence;
        (0, 0)
    };
    let display = displays.into_iter().nth(index).unwrap();
    let capturer = scrap::Capturer::new(display)
        .map_err(|e| format!("画面キャプチャを開始できませんでした: {e}"))?;
    Ok((capturer, width, height, origin))
}

#[cfg(feature = "screen")]
pub fn start(request: CaptureRequest) -> Result<ScreenCapture, String> {
    let CaptureRequest {
        tx,
        fps,
        epoch,
        display_index,
        resend,
    } = request;
    let stop = Arc::new(AtomicBool::new(false));
    let fps = Arc::new(AtomicU32::new(fps.clamp(1, 60)));
    let frames_sent = Arc::new(AtomicU64::new(0));
    let error = Arc::new(Mutex::new(None));
    let stop_thread = stop.clone();
    let fps_thread = fps.clone();
    let resend_thread = resend.clone();
    let frames_thread = frames_sent.clone();
    let error_thread = error.clone();
    // キャプチャ開始の成否を同期で受け取る。スレッドの中で黙って終わると
    // 「共有中表示なのに何も送られない」になるため、失敗理由を必ず返す。
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    std::thread::spawn(move || {
        let (mut capturer, mut width, mut height, mut origin) = match open_capturer(display_index) {
            Ok(opened) => opened,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        let _ = ready_tx.send(Ok(()));
        // 静止画面の再送用に最後のフレーム（カーソルなし）を保持する。
        let mut cached: Option<Arc<Vec<u8>>> = None;
        let mut last_sent = Instant::now() - Duration::from_secs(1);
        let mut last_resend_attempt: Option<Instant> = None;
        let mut last_cursor: Option<(i32, i32)> = None;
        // 保持フレーム（または新規フレーム）をカーソル付きで送る。
        // 戻り値 false は受け側終了（共有停止）でループを抜ける合図。
        let offer = |clean: &Arc<Vec<u8>>,
                     cursor: Option<(i32, i32)>,
                     width: u32,
                     height: u32|
         -> OfferResult {
            let frame = match cursor {
                Some((x, y)) => {
                    let mut drawn = (**clean).clone();
                    draw_cursor(&mut drawn, width, height, x, y);
                    Arc::new(drawn)
                }
                None => clean.clone(),
            };
            offer_frame(&tx, (epoch.load(Ordering::SeqCst), frame, width, height))
        };
        while !stop_thread.load(Ordering::Relaxed) {
            let interval = Duration::from_secs_f64(
                1.0 / fps_thread.load(Ordering::Relaxed).clamp(1, 60) as f64,
            );
            let want_resend = resend_thread.load(Ordering::SeqCst);
            // 再送要求は fps 間隔を待たずに応える。ただしキュー満杯で
            // 送れなかった場合の再試行は 50ms 空けて空回りを防ぐ。
            let resend_due = want_resend
                && last_resend_attempt
                    .map(|at| at.elapsed() >= Duration::from_millis(50))
                    .unwrap_or(true);
            if last_sent.elapsed() < interval && !resend_due {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            match capturer.frame() {
                Ok(frame) => {
                    let stride = if height > 0 {
                        frame.len() / height as usize
                    } else {
                        0
                    };
                    let row = width as usize * 4;
                    let packed: Vec<u8> = if stride == row {
                        frame.to_vec()
                    } else {
                        let mut out = Vec::with_capacity(row * height as usize);
                        for y in 0..height as usize {
                            let start = y * stride;
                            if start + row <= frame.len() {
                                out.extend_from_slice(&frame[start..start + row]);
                            }
                        }
                        out
                    };
                    let clean = Arc::new(packed);
                    cached = Some(clean.clone());
                    let cursor = cursor_in_display(origin, width, height);
                    match offer(&clean, cursor, width, height) {
                        OfferResult::Queued => {
                            frames_thread.fetch_add(1, Ordering::Relaxed);
                            last_sent = Instant::now();
                            last_cursor = cursor;
                            // 新規フレームが送れたので再送要求は満たされた。
                            resend_thread.store(false, Ordering::SeqCst);
                        }
                        OfferResult::DroppedFull => {
                            last_sent = Instant::now();
                            if want_resend {
                                last_resend_attempt = Some(Instant::now());
                            }
                        }
                        OfferResult::Disconnected => break,
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    // 静止画面。再送要求がある時と、カーソルだけ動いた時に
                    // 保持フレームを送り直す（後から入った相手・カーソル追従）。
                    let cursor = cursor_in_display(origin, width, height);
                    let cursor_moved = cursor != last_cursor;
                    if (resend_due || cursor_moved) && cached.is_some() {
                        let clean = cached.clone().unwrap();
                        match offer(&clean, cursor, width, height) {
                            OfferResult::Queued => {
                                frames_thread.fetch_add(1, Ordering::Relaxed);
                                last_sent = Instant::now();
                                last_cursor = cursor;
                                resend_thread.store(false, Ordering::SeqCst);
                            }
                            OfferResult::DroppedFull => {
                                last_sent = Instant::now();
                                if want_resend {
                                    last_resend_attempt = Some(Instant::now());
                                }
                            }
                            OfferResult::Disconnected => break,
                        }
                    } else {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
                Err(e) => {
                    // モニタの抜き差し・解像度変更・ロック画面等で DXGI の
                    // 複製が失効する（ACCESS_LOST）。数秒かけて開き直し、
                    // 復帰できたら共有を続ける。駄目なら理由を残して止める。
                    let mut recovered = false;
                    for _ in 0..20 {
                        if stop_thread.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(500));
                        if let Ok((new_capturer, w, h, o)) = open_capturer(display_index) {
                            capturer = new_capturer;
                            width = w;
                            height = h;
                            origin = o;
                            cached = None;
                            last_cursor = None;
                            // 復帰直後のフレームを新規ピア向けにも送り直す。
                            resend_thread.store(true, Ordering::SeqCst);
                            recovered = true;
                            break;
                        }
                    }
                    if !recovered {
                        if let Ok(mut slot) = error_thread.lock() {
                            *slot = Some(format!("画面キャプチャが止まりました: {e}"));
                        }
                        break;
                    }
                }
            }
        }
    });
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(ScreenCapture {
            stop,
            fps,
            frames_sent,
            error,
        }),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("画面キャプチャの開始がタイムアウトしました".into()),
    }
}

#[cfg(not(feature = "screen"))]
pub fn start(_request: CaptureRequest) -> Result<ScreenCapture, String> {
    Err("画面キャプチャは screen feature 有効時のみ使えます".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(value: u8) -> ScreenFrame {
        (1, Arc::new(vec![value; 4]), 1, 1)
    }

    #[test]
    fn offer_frame_drops_when_queue_full() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<ScreenFrame>(1);
        assert_eq!(offer_frame(&tx, frame(0)), OfferResult::Queued);
        // 満杯ではブロックせず捨てる
        assert_eq!(offer_frame(&tx, frame(1)), OfferResult::DroppedFull);
        assert_eq!(*rx.recv().unwrap().1, vec![0; 4]);
        drop(rx);
        assert_eq!(offer_frame(&tx, frame(2)), OfferResult::Disconnected);
    }

    #[test]
    fn draw_cursor_paints_border_and_fill_and_clips() {
        let mut bgra = vec![0u8; 20 * 20 * 4];
        draw_cursor(&mut bgra, 20, 20, 2, 3);
        let px = |x: usize, y: usize| &bgra[(y * 20 + x) * 4..(y * 20 + x) * 4 + 4];
        assert_eq!(px(2, 3), [0, 0, 0, 255]); // 左上の縁
        assert_eq!(px(3, 5), [255, 255, 255, 255]); // 中身
        assert_eq!(px(0, 0), [0, 0, 0, 0]); // 描いていない所はそのまま
                                            // 画面端でも落ちない
        draw_cursor(&mut bgra, 20, 20, 18, 18);
        draw_cursor(&mut bgra, 20, 20, -5, -5);
    }

    #[test]
    fn pick_monitor_origin_matches_size_and_occurrence() {
        // 主モニタ (0,0) 1920x1080、左に同寸法、右に小さいモニタ
        let rects = [
            (-1920, 0, 0, 1080),
            (0, 0, 1920, 1080),
            (1920, 0, 3200, 720),
        ];
        assert_eq!(pick_monitor_origin(&rects, 1920, 1080, 0), (-1920, 0));
        assert_eq!(pick_monitor_origin(&rects, 1920, 1080, 1), (0, 0));
        assert_eq!(pick_monitor_origin(&rects, 1280, 720, 0), (1920, 0));
        // 一致なし・occurrence 超過は安全側へ倒す
        assert_eq!(pick_monitor_origin(&rects, 800, 600, 0), (0, 0));
        assert_eq!(pick_monitor_origin(&rects, 1920, 1080, 9), (-1920, 0));
        assert_eq!(pick_monitor_origin(&[], 1920, 1080, 0), (0, 0));
    }
}

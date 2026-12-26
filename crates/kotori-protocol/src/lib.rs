//! Kotori Call のシグナリング・プロトコル。
//!
//! 音声・画面映像そのものは WebRTC (P2P mesh) で直接やり取りし、
//! サーバーは「部屋への入室」と「SDP / ICE candidate の中継」だけを行う。
//! そのためサーバーは非常に軽く、小さな VPS 1台で十分に動く想定。
//!
//! ワイヤ形式は JSON。`{"type":"join","room":"ABCD12","display_name":"あお"}`
//! のように `type` タグで判別する。

use serde::{Deserialize, Serialize};

/// P2P mesh の実用上限。これを超えると各自の上り帯域が厳しくなる。
pub const MAX_PEERS_PER_ROOM: usize = 8;

/// ログイン不要モードの既定シグナリング経路（EMQX 公開 MQTT ブローカー）。
/// アカウント登録なしで誰でも接続できる公開ブローカーを、接続情報
/// （SDP / ICE）の中継だけに使う。音声・画面は WebRTC で直接届く。
/// 公開ブローカーは学習・テスト用で稼働保証がなく、トピック名を知る人は
/// 中継内容を見られるため、部屋コードは推測できない長さにする
/// （[`RoomCode::generate_secret`]）。招待文を知らない人は部屋を見つけられない。
pub const PUBLIC_SIGNALING_URL: &str = "mqtts://broker.emqx.io:8084/mqtt";

/// この URL がログイン不要モード（公開 MQTT ブローカー経由）かどうか。
pub fn is_public_signaling_url(url: &str) -> bool {
    url.starts_with("mqtt://") || url.starts_with("mqtts://")
}

/// ルームコード。LAN/Tailscale 用は口頭で伝えやすい 4〜8 文字、
/// ログイン不要モード用は推測防止のため 20 文字の秘密コードを使う。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoomCode(String);

impl RoomCode {
    /// 入力を大文字化・空白除去して検証する。使える文字は英大文字と数字。
    /// 紛らわしい文字 (0/O, 1/I) は生成側では使わないが、入力としては受け付ける。
    pub fn parse(raw: &str) -> Result<Self, ProtocolError> {
        let normalized: String = normalize_text(raw)
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .map(|c| c.to_ascii_uppercase())
            .collect();
        if !(4..=32).contains(&normalized.len())
            || !normalized.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return Err(ProtocolError::InvalidRoomCode);
        }
        Ok(Self(normalized))
    }

    /// 乱数バイト列から 6 文字のコードを生成する（呼び出し側が乱数を用意する）。
    /// 紛らわしい 0/O/1/I を除いた 32 文字を使うので、1バイトの下位5bitで足りる。
    pub fn from_entropy(entropy: [u8; 6]) -> Self {
        const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        let code: String = entropy
            .iter()
            .map(|b| ALPHABET[(b & 0x1f) as usize] as char)
            .collect();
        Self(code)
    }

    /// ランダムな6文字コードを生成する（「部屋を作る」用）。
    /// 依存クレートを増やさないため、時刻・プロセスID・連番を
    /// splitmix64 で混ぜてエントロピーにする。友達同士の部屋コード用途で、
    /// 暗号学的な強さは狙っていない（コードを知る人だけが入れる前提）。
    pub fn generate() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut state = nanos
            ^ ((std::process::id() as u64) << 32)
            ^ COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        let mut entropy = [0u8; 6];
        for byte in &mut entropy {
            // splitmix64
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            *byte = (z ^ (z >> 31)) as u8;
        }
        Self::from_entropy(entropy)
    }

    /// ログイン不要モード用の秘密コード（20文字・約100bit）。
    /// 公開ブローカー上ではこのコード自体が部屋の鍵になるので、
    /// OS の暗号学的乱数で作る。招待文に含めて友達へ渡す前提で、
    /// 口頭で読み上げる用途ではない。
    pub fn generate_secret() -> Self {
        const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        let mut entropy = [0u8; 20];
        if getrandom::fill(&mut entropy).is_err() {
            // OS乱数が使えない異常時は時刻ベースへ落とす（接続自体は止めない）。
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            let mut state = nanos ^ ((std::process::id() as u64) << 32);
            for byte in &mut entropy {
                state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                *byte = (z ^ (z >> 31)) as u8;
            }
        }
        Self(
            entropy
                .iter()
                .map(|b| ALPHABET[(b & 0x1f) as usize] as char)
                .collect(),
        )
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RoomCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 部屋の中で一意なピアID。サーバーが入室時に割り当てる。
pub type PeerId = String;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub peer_id: PeerId,
    pub display_name: String,
    pub muted: bool,
    pub sharing: bool,
}

/// WebRTC の接続確立に必要な中継ペイロード。中身はサーバーでは解釈しない。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SignalPayload {
    Offer {
        sdp: String,
    },
    Answer {
        sdp: String,
    },
    IceCandidate {
        candidate: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sdp_mid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sdp_mline_index: Option<u16>,
    },
}

/// クライアント → シグナリングサーバー
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Join {
        room: RoomCode,
        display_name: String,
    },
    Leave,
    /// 特定のピア宛てに SDP / ICE を中継してもらう。
    Signal {
        to: PeerId,
        payload: SignalPayload,
    },
    SetMute {
        muted: bool,
    },
    SetSharing {
        sharing: bool,
    },
    Ping,
}

/// シグナリングサーバー → クライアント
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Joined {
        peer_id: PeerId,
        room: RoomCode,
        /// 自分より先に入っていたピア一覧。後から入った側が offer を出す。
        peers: Vec<PeerInfo>,
    },
    PeerJoined {
        peer: PeerInfo,
    },
    PeerLeft {
        peer_id: PeerId,
    },
    Signal {
        from: PeerId,
        payload: SignalPayload,
    },
    PeerState {
        peer_id: PeerId,
        muted: bool,
        sharing: bool,
    },
    Error {
        code: String,
        message: String,
    },
    Pong,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolError {
    InvalidRoomCode,
    InvalidDisplayName,
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRoomCode => {
                write!(f, "ルームコードは4〜32文字の英数字で入力してください")
            }
            Self::InvalidDisplayName => write!(f, "表示名は1〜32文字で入力してください"),
        }
    }
}

impl std::error::Error for ProtocolError {}

/// 招待（サーバーURL＋ルームコード）。友達へ渡す文面と、
/// 貼り付けられた文面からの読み取りを共通化する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invite {
    pub server_url: String,
    pub room_code: RoomCode,
}

impl Invite {
    /// 友達へ送る招待文。受け取った側はこれを丸ごと貼るだけで入れる。
    pub fn to_text(&self) -> String {
        format!(
            "Kotori Callで話そう🐦 サーバー: {} ルームコード: {}",
            self.server_url, self.room_code
        )
    }

    /// 招待文・招待リンク・素の「ws://… コード」混じり文から読み取る。
    pub fn parse(text: &str) -> Option<Self> {
        // 全角英数字・全角スペースを半角へ寄せ、ゼロ幅文字と BOM を落とす。
        // コピー経路（チャットアプリ等）で混ざっても同じ招待として読めるように。
        let text = normalize_text(text);

        // kotori://join?server=<urlencoded>&code=ABC123 形式
        if let Some(start) = find_ascii_case_insensitive(&text, "kotori://join?") {
            let query = text[start + "kotori://join?".len()..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_end_matches(|c: char| "、。,.）)】」\"'".contains(c));
            let mut server = None;
            let mut code = None;
            for pair in query.split('&') {
                if let Some((key, value)) = pair.split_once('=') {
                    if key.eq_ignore_ascii_case("server") {
                        server = Some(normalize_text(&percent_decode(value)));
                    } else if key.eq_ignore_ascii_case("code") {
                        code = Some(percent_decode(value));
                    }
                }
            }
            if let (Some(server_url), Some(code)) = (server, code) {
                if let Ok(room_code) = RoomCode::parse(&code) {
                    return Some(Self {
                        server_url,
                        room_code,
                    });
                }
            }
            // リンクが壊れていても、文中に素の URL＋コードがあればそちらを読む。
        }

        // 文中の ws:// / wss:// / mqtt:// / mqtts:// URL を探す。
        // 「サーバー:ws://…」のように空白なしでくっついていても拾う。
        let (server_url, url_start, url_end) = extract_server_url(&text)?;
        let rest = format!("{} {}", &text[..url_start], &text[url_end..]);
        let tokens = tokenize(&rest);
        let fragments: Vec<Option<Fragment>> = tokens.iter().map(|t| fragment_of(t)).collect();

        // 「ルームコード: …」ラベル直後が一番確実。ラベルが複数あれば
        // 最後のもの（実際の招待文）を優先する。
        for label_end in label_ends(&tokens).into_iter().rev() {
            let after: Vec<&Fragment> = fragments[label_end..]
                .iter()
                .take_while(|f| f.is_some())
                .map(|f| f.as_ref().unwrap())
                .collect();
            if after.is_empty() {
                continue;
            }
            return parse_labelled(&after).map(|room_code| Self {
                server_url: server_url.clone(),
                room_code,
            });
        }

        // ラベルなし: まず単体で20文字のコード（数字が無く英字だけでも可）。
        // 「Kotori Call」の CALL 等のブランド語・ラベル語は候補にしない
        // （fragment_of で除外済み）。
        for fragment in fragments.iter().flatten() {
            if fragment.code.len() == 20 {
                return Some(Self {
                    server_url,
                    room_code: RoomCode(fragment.code.clone()),
                });
            }
        }

        // 空白・改行で分割された20文字コードは、結合してちょうど20文字に
        // なる場合だけ採用する。
        if let Some(code) = joined_split_code(&fragments) {
            return Some(Self {
                server_url,
                room_code: code,
            });
        }

        // 分割されたらしい断片（結合しても20文字にならない）は候補から外す。
        // 前半だけ拾って別部屋に入る事故を防ぐ。
        let suppressed = suppressed_fragments(&fragments);

        // 長い英数字コード（12文字以上）はその場で確定。
        for (i, fragment) in fragments.iter().enumerate() {
            if suppressed[i] {
                continue;
            }
            if let Some(fragment) = fragment {
                if fragment.code.len() >= 12 && fragment.has_digit && fragment.has_upper {
                    return Some(Self {
                        server_url,
                        room_code: RoomCode(fragment.code.clone()),
                    });
                }
            }
        }

        // 残りはコードらしい順（数字+大文字 > 大文字のみ > 数字を含む）に、
        // 同順位なら長いものを優先する。小文字だけの英単語は文章中の単語と
        // 区別できないので、ラベルなしでは候補にしない。
        let mut best: Option<(u8, usize, &Fragment)> = None;
        for (i, fragment) in fragments.iter().enumerate() {
            if suppressed[i] {
                continue;
            }
            let Some(fragment) = fragment else { continue };
            if !(4..=32).contains(&fragment.code.len()) {
                continue;
            }
            let tier = if fragment.has_digit && fragment.has_upper {
                3
            } else if !fragment.has_lower {
                2
            } else if fragment.has_digit {
                1
            } else {
                continue;
            };
            let better = match best {
                None => true,
                Some((best_tier, best_len, _)) => {
                    tier > best_tier || (tier == best_tier && fragment.code.len() > best_len)
                }
            };
            if better {
                best = Some((tier, fragment.code.len(), fragment));
            }
        }
        best.map(|(_, _, fragment)| Self {
            server_url,
            room_code: RoomCode(fragment.code.clone()),
        })
    }
}

/// 全角英数字・全角記号（U+FF01..=U+FF5E）を半角へ、全角スペースを
/// 半角スペースへ寄せ、ゼロ幅文字（U+200B..=U+200D, U+2060）と
/// BOM（U+FEFF）、ソフトハイフン（U+00AD）を除去する。
fn normalize_text(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !matches!(
                c,
                '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}' | '\u{00ad}'
            )
        })
        .map(|c| match c {
            '\u{3000}' => ' ',
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            _ => c,
        })
        .collect()
}

fn find_ascii_case_insensitive(text: &str, needle: &str) -> Option<usize> {
    text.char_indices().find_map(|(i, _)| {
        text[i..]
            .get(..needle.len())
            .filter(|head| head.eq_ignore_ascii_case(needle))
            .map(|_| i)
    })
}

/// 文中からサーバー URL を切り出す。戻り値は (URL, 開始位置, 終了位置)。
/// スキームは小文字化する。
fn extract_server_url(text: &str) -> Option<(String, usize, usize)> {
    const SCHEMES: [&str; 4] = ["mqtts://", "wss://", "mqtt://", "ws://"];
    for (start, _) in text.char_indices() {
        for scheme in SCHEMES {
            let Some(head) = text[start..].get(..scheme.len()) else {
                continue;
            };
            if !head.eq_ignore_ascii_case(scheme) {
                continue;
            }
            let raw_end = text[start..]
                .find(|c: char| c.is_whitespace() || "、。,）)】」\"'<>🐦「【(（".contains(c))
                .map(|offset| start + offset)
                .unwrap_or(text.len());
            let url = text[start..raw_end].trim_end_matches(['.', ';', ':', '!', '?']);
            if url.len() <= scheme.len() {
                continue;
            }
            return Some((
                format!("{}{}", scheme, &url[scheme.len()..]),
                start,
                start + url.len(),
            ));
        }
    }
    None
}

fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || "：:、,。;；・/|".contains(c))
        .map(|w| {
            w.trim_matches(|c: char| "（）()【】「」『』\"'<>🐦".contains(c))
                .to_string()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

/// コード候補の断片。ハイフンは除去し大文字化した形を保持する。
#[derive(Debug, Clone)]
struct Fragment {
    code: String,
    has_digit: bool,
    has_upper: bool,
    has_lower: bool,
}

impl Fragment {
    /// 生成コードらしい見た目か（小文字だけの英単語ではない）。
    fn code_like(&self) -> bool {
        !self.has_lower || self.has_digit
    }
}

fn fragment_of(token: &str) -> Option<Fragment> {
    // ブランド語・ラベル語はコード候補にしない。「Call」由来の CALL を
    // 拾って別部屋に入る誤検出を防ぐ（実際のコードがこの語そのものの場合
    // だけ手入力が必要になるが、生成コードではまず起きない）。
    const EXCLUDED: [&str; 7] = ["KOTORI", "CALL", "SERVER", "ROOM", "CODE", "JOIN", "INVITE"];
    if !token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    let code: String = token
        .chars()
        .filter(|c| *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if code.is_empty() || code.len() > 32 || EXCLUDED.contains(&code.as_str()) {
        return None;
    }
    Some(Fragment {
        has_digit: token.chars().any(|c| c.is_ascii_digit()),
        has_upper: token.chars().any(|c| c.is_ascii_uppercase()),
        has_lower: token.chars().any(|c| c.is_ascii_lowercase()),
        code,
    })
}

/// 「ルームコード」「コード」「code」「room code」等のラベルの直後の位置一覧。
fn label_ends(tokens: &[String]) -> Vec<usize> {
    let mut ends = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        if matches!(
            token.as_str(),
            "ルームコード" | "ルームコードは" | "コード" | "コードは"
        ) || token.eq_ignore_ascii_case("code")
            || token.eq_ignore_ascii_case("roomcode")
            || token.eq_ignore_ascii_case("room_code")
        {
            ends.push(i + 1);
        } else if token.eq_ignore_ascii_case("room")
            && tokens
                .get(i + 1)
                .is_some_and(|next| next.eq_ignore_ascii_case("code"))
        {
            ends.push(i + 2);
        }
    }
    ends
}

/// 分割された20文字コードらしい並びか。結合しても20文字にならない場合に
/// 断片を誤採用しないための判定。短いコード（4〜8文字）の後ろに英単語が
/// 続く通常の文面まで弾かないよう、長さの条件を付けている。
fn looks_like_split_attempt(fragments: &[&Fragment]) -> bool {
    if fragments.len() < 2 || fragments.iter().any(|f| !f.code_like()) {
        return false;
    }
    let total: usize = fragments.iter().map(|f| f.code.len()).sum();
    if total < 12 {
        return false;
    }
    if fragments[0].code.len() < 9 && fragments.iter().any(|f| f.code.len() < 2) {
        return false;
    }
    fragments[0].code.len() >= 9
        || total >= 16
        || (fragments.len() >= 3 && fragments.iter().all(|f| f.code.len() >= 4))
}

/// ラベル直後の断片列からコードを決める。分割コードは結合して
/// ちょうど20文字になる場合のみ採用し、ならない分割らしい並びは
/// 前半だけ拾わずに `None`（＝読めない）を返す。
fn parse_labelled(after: &[&Fragment]) -> Option<RoomCode> {
    let first = after[0];
    if first.code.len() == 20 {
        return Some(RoomCode(first.code.clone()));
    }
    if after.len() >= 2 {
        // 結合してちょうど20文字になる接頭辞があればそれが分割コード。
        let mut joined = String::new();
        for fragment in after {
            joined.push_str(&fragment.code);
            if joined.len() == 20 {
                return Some(RoomCode(joined));
            }
            if joined.len() > 20 {
                break;
            }
        }
        if looks_like_split_attempt(after) {
            return None;
        }
        if first.code.len() < 4 {
            // 先頭が単体では短すぎる場合は、短いコードの分割として結合する
            // （例:「AB C234」）。英単語を巻き込まないようコードらしい
            // 断片だけを対象にする。
            let mut joined = String::new();
            for fragment in after {
                if !fragment.code_like() {
                    break;
                }
                joined.push_str(&fragment.code);
                if joined.len() >= 4 {
                    return (joined.len() <= 32).then_some(RoomCode(joined));
                }
            }
            return None;
        }
    }
    (4..=32)
        .contains(&first.code.len())
        .then(|| RoomCode(first.code.clone()))
}

/// ラベルなし文中で、空白・改行分割された20文字コードを探す。
/// 結合してちょうど20文字になり、かつ断片がコードらしい場合のみ採用。
fn joined_split_code(fragments: &[Option<Fragment>]) -> Option<RoomCode> {
    for start in 0..fragments.len() {
        let Some(first) = &fragments[start] else {
            continue;
        };
        let mut joined = String::new();
        let mut count = 0;
        let mut all_code_like = true;
        for fragment in fragments[start..].iter().map_while(|f| f.as_ref()) {
            joined.push_str(&fragment.code);
            count += 1;
            all_code_like &= fragment.code_like();
            if joined.len() == 20 && count >= 2 {
                // 小文字だけの英単語の並びが偶然20文字になる誤検出を避ける。
                // 先頭断片が長い（短いコードではあり得ない）場合は例外。
                if all_code_like || first.code.len() >= 8 {
                    return Some(RoomCode(joined));
                }
                break;
            }
            if joined.len() > 20 {
                break;
            }
        }
    }
    None
}

/// 分割コードの断片らしい並び（結合しても20文字にならないもの）に
/// 属する断片を候補から外すための印。
fn suppressed_fragments(fragments: &[Option<Fragment>]) -> Vec<bool> {
    let mut suppressed = vec![false; fragments.len()];
    let mut run_start = 0;
    while run_start < fragments.len() {
        // コードらしい断片の連続区間を取り出す。
        let mut run_end = run_start;
        while run_end < fragments.len()
            && fragments[run_end].as_ref().is_some_and(|f| f.code_like())
        {
            run_end += 1;
        }
        if run_end > run_start {
            let run: Vec<&Fragment> = fragments[run_start..run_end]
                .iter()
                .map(|f| f.as_ref().unwrap())
                .collect();
            if looks_like_split_attempt(&run) {
                suppressed[run_start..run_end].fill(true);
            }
            run_start = run_end;
        } else {
            run_start += 1;
        }
    }
    suppressed
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        // 文字列スライスで切り取るとマルチバイト文字の途中で切れて
        // パニックするため、バイト単位で16進数字かどうかだけを見る。
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let hex = |b: u8| match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                _ => b - b'A' + 10,
            };
            out.push(hex(bytes[i + 1]) * 16 + hex(bytes[i + 2]));
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 表示名の検証（前後空白を除いて 1〜32 文字）。
pub fn validate_display_name(raw: &str) -> Result<String, ProtocolError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 32 {
        return Err(ProtocolError::InvalidDisplayName);
    }
    Ok(name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_code_normalizes_input() {
        assert_eq!(RoomCode::parse(" ab-cd12 ").unwrap().as_str(), "ABCD12");
        assert_eq!(RoomCode::parse("ao42").unwrap().as_str(), "AO42");
    }

    #[test]
    fn room_code_rejects_bad_input() {
        assert!(RoomCode::parse("abc").is_err()); // 短すぎる
        assert!(RoomCode::parse("abcdefghijklmnopqrstuvwxyzabcdefg").is_err()); // 長すぎる
        assert!(RoomCode::parse("あいうえ").is_err()); // 英数字以外
        assert!(RoomCode::parse("").is_err());
    }

    #[test]
    fn room_code_from_entropy_avoids_confusing_chars() {
        let code = RoomCode::from_entropy([0, 31, 7, 200, 55, 99]);
        assert_eq!(code.as_str().len(), 6);
        assert!(!code.as_str().contains(['0', 'O', '1', 'I']));
        // 生成したコードはそのまま parse できる
        assert_eq!(RoomCode::parse(code.as_str()).unwrap(), code);
    }

    #[test]
    fn generated_room_codes_are_valid_and_varied() {
        let codes: std::collections::HashSet<String> = (0..100)
            .map(|_| RoomCode::generate().as_str().to_string())
            .collect();
        // 連番を混ぜているので連続生成でもほぼ全部違う
        assert!(codes.len() > 90, "codes: {codes:?}");
        for code in &codes {
            assert_eq!(code.len(), 6);
            assert!(!code.contains(['0', 'O', '1', 'I']));
            assert_eq!(RoomCode::parse(code).unwrap().as_str(), code);
        }
    }

    #[test]
    fn secret_room_code_is_long_and_valid() {
        let a = RoomCode::generate_secret();
        let b = RoomCode::generate_secret();
        assert_eq!(a.as_str().len(), 20);
        assert_ne!(a, b);
        assert_eq!(RoomCode::parse(a.as_str()).unwrap(), a);
        assert!(is_public_signaling_url(PUBLIC_SIGNALING_URL));
        assert!(!is_public_signaling_url("ws://100.1.2.3:8080/ws"));
    }

    #[test]
    fn public_invite_roundtrip() {
        let invite = Invite {
            server_url: PUBLIC_SIGNALING_URL.into(),
            room_code: RoomCode::generate_secret(),
        };
        assert_eq!(Invite::parse(&invite.to_text()), Some(invite));
    }

    #[test]
    fn join_message_json_roundtrip() {
        let msg = ClientMessage::Join {
            room: RoomCode::parse("KOTORI").unwrap(),
            display_name: "あお".into(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(
            json,
            r#"{"type":"join","room":"KOTORI","display_name":"あお"}"#
        );
        assert_eq!(serde_json::from_str::<ClientMessage>(&json).unwrap(), msg);
    }

    #[test]
    fn signal_message_json_roundtrip() {
        let msg = ServerMessage::Signal {
            from: "peer-1".into(),
            payload: SignalPayload::IceCandidate {
                candidate: "candidate:1 1 udp 1 192.168.0.2 5000 typ host".into(),
                sdp_mid: Some("0".into()),
                sdp_mline_index: Some(0),
            },
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(serde_json::from_str::<ServerMessage>(&json).unwrap(), msg);
    }

    #[test]
    fn invite_text_roundtrip() {
        let invite = Invite {
            server_url: "ws://100.101.102.103:8080/ws".into(),
            room_code: RoomCode::parse("ABC234").unwrap(),
        };
        assert_eq!(Invite::parse(&invite.to_text()), Some(invite));
    }

    #[test]
    fn invite_parse_variants() {
        // iOS版の複数行招待文
        let ios = "Kotori Call 招待\nサーバー: ws://192.168.1.5:8080/ws\nルームコード: XYZ789";
        let parsed = Invite::parse(ios).unwrap();
        assert_eq!(parsed.server_url, "ws://192.168.1.5:8080/ws");
        assert_eq!(parsed.room_code.as_str(), "XYZ789");
        // 招待リンク
        let link = "kotori://join?server=ws%3A%2F%2F100.1.2.3%3A8080%2Fws&code=ABC234";
        let parsed = Invite::parse(link).unwrap();
        assert_eq!(parsed.server_url, "ws://100.1.2.3:8080/ws");
        assert_eq!(parsed.room_code.as_str(), "ABC234");
        // URLが無ければ読めない
        assert!(Invite::parse("コードは ABC234 だよ").is_none());
    }

    #[test]
    fn percent_decode_multibyte_boundary_no_panic() {
        // 「%あa」のように % の後ろがマルチバイト文字でも境界で切らない。
        assert_eq!(percent_decode("%あa"), "%あa");
        assert_eq!(percent_decode("%Aあ"), "%Aあ");
        assert_eq!(percent_decode("あ%"), "あ%");
        assert_eq!(percent_decode("%2"), "%2");
        assert_eq!(percent_decode("%ZZ"), "%ZZ");
        assert_eq!(percent_decode("%41%42"), "AB");
        assert_eq!(percent_decode("%E3%81%82"), "あ");
        // 招待リンク経由でもパニックせず、読めなければ None になる。
        assert!(Invite::parse("kotori://join?server=%あa&code=%あa").is_none());
    }

    #[test]
    fn invite_parse_fullwidth_and_zero_width() {
        // 全角英数字・全角スペース・全角コロン、BOM・ゼロ幅文字混じり。
        let text = "\u{feff}Kotori\u{200b} Callで話そう🐦\u{3000}サーバー： mqtts://broker.emqx.io:8084/mqtt\u{3000}ルームコード： ＡＢＣＤＥＦＧＨ\u{200d}２３４５６７８９ＪＫＬＭ";
        let parsed = Invite::parse(text).unwrap();
        assert_eq!(parsed.server_url, PUBLIC_SIGNALING_URL);
        assert_eq!(parsed.room_code.as_str(), "ABCDEFGH23456789JKLM");
        // 全角の URL と短いコード。
        let parsed =
            Invite::parse("サーバー： ｗｓ：／／１９２．１６８．１．５：８０８０／ｗｓ ルームコード： ＸＹＺ７８９")
                .unwrap();
        assert_eq!(parsed.server_url, "ws://192.168.1.5:8080/ws");
        assert_eq!(parsed.room_code.as_str(), "XYZ789");
        // コード単体の入力でも全角・ゼロ幅を受け付ける。
        assert_eq!(
            RoomCode::parse("ＡＢ\u{200b}Ｃ２３４").unwrap().as_str(),
            "ABC234"
        );
    }

    #[test]
    fn invite_parse_split_secret_code() {
        let code = "ABCDEFGH23456789JKLM";
        // 空白で2分割（ラベルあり）。
        let text = format!(
            "Kotori Callで話そう🐦 サーバー: {PUBLIC_SIGNALING_URL} ルームコード: ABCDEFGH23 456789JKLM"
        );
        assert_eq!(Invite::parse(&text).unwrap().room_code.as_str(), code);
        // 改行で4文字ずつ分割。
        let text = format!(
            "Kotori Call 招待\nサーバー: {PUBLIC_SIGNALING_URL}\nルームコード: ABCD\nEFGH\n2345\n6789\nJKLM"
        );
        assert_eq!(Invite::parse(&text).unwrap().room_code.as_str(), code);
        // 全角スペースで分割。
        let text =
            format!("サーバー: {PUBLIC_SIGNALING_URL} ルームコード: ABCDEFGH2345\u{3000}6789JKLM");
        assert_eq!(Invite::parse(&text).unwrap().room_code.as_str(), code);
        // ラベルなしの分割。
        let text = format!("{PUBLIC_SIGNALING_URL} ABCDEFGH23 456789JKLM");
        assert_eq!(Invite::parse(&text).unwrap().room_code.as_str(), code);
    }

    #[test]
    fn invite_parse_split_code_rejects_fragments() {
        // 結合しても20文字にならない分割は、前半だけ拾わずに読めない扱い。
        for code_part in [
            "ABCDEFGH23 456789JKL",   // 10+9=19文字（1文字欠け）
            "ABCDEFGH2345 6789JKL",   // 12+7=19文字
            "ABCD EFGH 2345 6789",    // 4文字×4=16文字（1グループ欠け）
            "ABCDEFGH23 456789JKLMX", // 10+11=21文字
        ] {
            let text = format!(
                "Kotori Callで話そう🐦 サーバー: {PUBLIC_SIGNALING_URL} ルームコード: {code_part}"
            );
            assert!(Invite::parse(&text).is_none(), "code_part: {code_part}");
            // ラベルなしでも断片を拾わない。
            let text = format!("Kotori Call {PUBLIC_SIGNALING_URL} {code_part}");
            assert!(Invite::parse(&text).is_none(), "code_part: {code_part}");
        }
        // 短いコードの後ろに英単語が続く通常の文面は弾かない。
        let parsed =
            Invite::parse("サーバー: ws://192.168.1.5:8080/ws ルームコード: ABC234 THANKS")
                .unwrap();
        assert_eq!(parsed.room_code.as_str(), "ABC234");
    }

    #[test]
    fn invite_parse_call_is_not_a_code_and_letter_only_secret() {
        // 数字なし20文字（英字のみ）コードを採用し、CALL を拾わない。
        let text = format!(
            "Kotori Call 招待\nサーバー: {PUBLIC_SIGNALING_URL}\nルームコード: ABCDEFGHIJKLMNOPQRST"
        );
        assert_eq!(
            Invite::parse(&text).unwrap().room_code.as_str(),
            "ABCDEFGHIJKLMNOPQRST"
        );
        // ラベルなしでも英字のみ20文字を採用する。
        let text = format!("Kotori Call {PUBLIC_SIGNALING_URL} ABCDEFGHIJKLMNOPQRST");
        assert_eq!(
            Invite::parse(&text).unwrap().room_code.as_str(),
            "ABCDEFGHIJKLMNOPQRST"
        );
        // コードが無ければ CALL をコードとして読まない。
        assert!(Invite::parse("Kotori Call 招待 サーバー: ws://192.168.1.5:8080/ws").is_none());
    }

    #[test]
    fn display_name_validation() {
        assert_eq!(validate_display_name("  あお ").unwrap(), "あお");
        assert!(validate_display_name("   ").is_err());
        assert!(validate_display_name(&"あ".repeat(33)).is_err());
    }
}

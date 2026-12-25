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
        let normalized: String = raw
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
        // kotori://join?server=<urlencoded>&code=ABC123 形式
        if let Some(query) = text.split("kotori://join?").nth(1) {
            let query = query.split_whitespace().next().unwrap_or("");
            let mut server = None;
            let mut code = None;
            for pair in query.split('&') {
                if let Some(v) = pair.strip_prefix("server=") {
                    server = Some(percent_decode(v));
                } else if let Some(v) = pair.strip_prefix("code=") {
                    code = Some(percent_decode(v));
                }
            }
            if let (Some(server_url), Some(code)) = (server, code) {
                return Some(Self {
                    server_url,
                    room_code: RoomCode::parse(&code).ok()?,
                });
            }
        }
        // 文中の ws:// / wss:// URL と、ルームコードらしい単語を探す。
        let server_url = text
            .split_whitespace()
            .map(|w| w.trim_matches(|c: char| "、。,.）)】」\"'".contains(c)))
            .find(|w| {
                w.starts_with("ws://")
                    || w.starts_with("wss://")
                    || w.starts_with("mqtt://")
                    || w.starts_with("mqtts://")
            })?
            .to_string();
        let rest = text.replace(&server_url, " ");
        // 「ルームコード: ABC123」優先。ログイン不要モードの20文字秘密コードも
        // ここで拾う（英数字と数字を含む長い単語を優先する）。
        let mut fallback: Option<RoomCode> = None;
        for word in rest.split(|c: char| c.is_whitespace() || "：:、,。".contains(c)) {
            let word = word.trim_matches(|c: char| "（）()【】「」\"'".contains(c));
            if word.is_empty() || word.eq_ignore_ascii_case("kotori") || word == "Callで話そう🐦"
            {
                continue;
            }
            if let Ok(code) = RoomCode::parse(word) {
                // 数字だけ・小文字だけの英単語は誤検出しやすいので後回し。
                let has_digit = word.chars().any(|c| c.is_ascii_digit());
                let has_upper = word.chars().any(|c| c.is_ascii_uppercase());
                if has_digit && has_upper && word.len() >= 12 {
                    return Some(Self {
                        server_url,
                        room_code: code,
                    });
                }
                if has_digit && has_upper {
                    // 短いコードは後続に長い秘密コードが無いか見てから決める。
                    if fallback
                        .as_ref()
                        .map(|c| c.as_str().len() < code.as_str().len())
                        .unwrap_or(true)
                    {
                        fallback = Some(code);
                    }
                    continue;
                }
                fallback.get_or_insert(code);
            }
        }
        fallback.map(|room_code| Self {
            server_url,
            room_code,
        })
    }
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&raw[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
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
    fn display_name_validation() {
        assert_eq!(validate_display_name("  あお ").unwrap(), "あお");
        assert!(validate_display_name("   ").is_err());
        assert!(validate_display_name(&"あ".repeat(33)).is_err());
    }
}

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

/// ルームコード。友達に口頭・チャットで伝えやすい 4〜8 文字の英数字。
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
        if !(4..=8).contains(&normalized.len())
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
                write!(f, "ルームコードは4〜8文字の英数字で入力してください")
            }
            Self::InvalidDisplayName => write!(f, "表示名は1〜32文字で入力してください"),
        }
    }
}

impl std::error::Error for ProtocolError {}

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
        assert!(RoomCode::parse("abcdefghi").is_err()); // 長すぎる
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
    fn display_name_validation() {
        assert_eq!(validate_display_name("  あお ").unwrap(), "あお");
        assert!(validate_display_name("   ").is_err());
        assert!(validate_display_name(&"あ".repeat(33)).is_err());
    }
}

//! ICE サーバー設定（STUN + TURN）。
//!
//! 直接つながらない NAT 同士（対称 NAT / CGNAT / UDP 禁止環境）でも
//! 通話できるよう、既定で TURN 中継も候補に入れる。
//! TURN は Metered の Open Relay Project（無料・登録不要で公開されている
//! 静的認証方式。https://www.metered.ca/tools/openrelay/ ）を使う。
//! 認証は TURN REST API 方式（username=有効期限、credential=HMAC-SHA1）で、
//! 秘密鍵は公式ページに公開されているもの。稼働保証はないので、
//! 直接接続できる相手とは従来どおり P2P でつながり、TURN は最後の手段。
//! 声・画面は DTLS-SRTP で暗号化されたまま中継される。

use std::time::{SystemTime, UNIX_EPOCH};

/// ICE サーバー1件（STUN は認証なし、TURN は username/credential 付き）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceServer {
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

impl IceServer {
    pub fn urls_only(urls: Vec<String>) -> Self {
        Self {
            urls,
            username: String::new(),
            credential: String::new(),
        }
    }
}

/// Open Relay の静的認証ホストと、公式ページ公開の秘密鍵。
const OPENRELAY_HOST: &str = "staticauth.openrelay.metered.ca";
const OPENRELAY_SECRET: &str = "openrelayprojectsecret";
/// TURN 認証の有効期間（秒）。通話中に切れないよう1日。
const TURN_CREDENTIAL_TTL_SECS: u64 = 86_400;

/// 既定の ICE サーバー。STUN 2件 + TURN（UDP/TCP/TLS、80/443）。
pub fn default_ice_servers() -> Vec<IceServer> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    openrelay_ice_servers(now)
}

fn openrelay_ice_servers(now_secs: u64) -> Vec<IceServer> {
    let username = format!("{}:kotori", now_secs + TURN_CREDENTIAL_TTL_SECS);
    let credential = turn_credential(OPENRELAY_SECRET, &username);
    vec![
        IceServer::urls_only(vec![
            "stun:stun.l.google.com:19302".to_string(),
            "stun:stun.cloudflare.com:3478".to_string(),
        ]),
        IceServer {
            urls: vec![
                format!("turn:{OPENRELAY_HOST}:80?transport=udp"),
                format!("turn:{OPENRELAY_HOST}:80?transport=tcp"),
                format!("turn:{OPENRELAY_HOST}:443?transport=tcp"),
                format!("turns:{OPENRELAY_HOST}:443?transport=tcp"),
            ],
            username,
            credential,
        },
    ]
}

/// TURN REST API 方式の credential = base64(HMAC-SHA1(secret, username))。
pub fn turn_credential(secret: &str, username: &str) -> String {
    base64_encode(&hmac_sha1(secret.as_bytes(), username.as_bytes()))
}

fn hmac_sha1(key: &[u8], message: &[u8]) -> [u8; 20] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        key_block[..20].copy_from_slice(&sha1(key));
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + message.len());
    inner.extend(key_block.iter().map(|b| b ^ 0x36));
    inner.extend_from_slice(message);
    let inner_hash = sha1(&inner);
    let mut outer = Vec::with_capacity(64 + 20);
    outer.extend(key_block.iter().map(|b| b ^ 0x5c));
    outer.extend_from_slice(&inner_hash);
    sha1(&outer)
}

/// SHA-1（FIPS 180-1）。依存を増やさないための最小実装。
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b[2] & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha1_known_vectors() {
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        // 64バイト超（鍵が長い場合の経路）も確認。
        assert_eq!(
            hex(&sha1(&[b'a'; 1000])),
            "291e9a6c66994949b57ba5e650361e98fc36b1ba"
        );
    }

    #[test]
    fn hmac_sha1_rfc2202_vectors() {
        assert_eq!(
            hex(&hmac_sha1(&[0x0b; 20], b"Hi There")),
            "b617318655057264e28bc0b6fb378c8ef146be00"
        );
        assert_eq!(
            hex(&hmac_sha1(b"Jefe", b"what do ya want for nothing?")),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
        // 鍵がブロック長を超える場合。
        assert_eq!(
            hex(&hmac_sha1(
                &[0xaa; 80],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "aa4ae5e15272d00e95705637ce8a3b55ed402112"
        );
    }

    #[test]
    fn base64_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn default_servers_include_turn_with_credentials() {
        let servers = openrelay_ice_servers(1_700_000_000);
        assert_eq!(servers.len(), 2);
        assert!(servers[0].urls.iter().all(|u| u.starts_with("stun:")));
        let turn = &servers[1];
        assert!(turn.urls.iter().any(|u| u.contains("transport=udp")));
        assert!(turn.urls.iter().any(|u| u.contains(":443?transport=tcp")));
        assert!(turn.urls.iter().any(|u| u.starts_with("turns:")));
        assert_eq!(turn.username, "1700086400:kotori");
        assert_eq!(
            turn.credential,
            turn_credential(OPENRELAY_SECRET, &turn.username)
        );
        assert!(!turn.credential.is_empty());
    }
}

//! クライアント側の通話セッション状態機械。
//!
//! WebSocket や WebRTC そのものには触れず、シグナリングサーバーから来た
//! [`ServerMessage`] を「次に何をすべきか」([`SessionAction`]) に変換する。
//! こうしておくと Windows / Android どちらの UI からも同じロジックを使え、
//! ネットワークなしで単体テストできる。
//!
//! 接続の約束事: **後から入った側が、先にいた全員へ offer を出す。**
//! 先にいた側は offer を待つだけなので、両側から同時に offer が飛ぶ
//! (glare) ことがない。

use std::collections::BTreeMap;

use kotori_protocol::{
    validate_display_name, ClientMessage, PeerId, PeerInfo, ProtocolError, RoomCode, ServerMessage,
    SignalPayload, MAX_PEERS_PER_ROOM,
};

/// セッションが呼び出し側（UI / WebRTC 層）にやってほしいこと。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionAction {
    /// このピアへ WebRTC の offer を作って送る。
    CreateOffer { to: PeerId },
    /// 受信した SDP / ICE を、そのピアの WebRTC 接続へ渡す。
    DeliverSignal {
        from: PeerId,
        payload: SignalPayload,
    },
    /// 新しいピアが入ってきた（相手から offer が来るのを待つ）。
    PeerJoined { peer: PeerInfo },
    /// ピアが抜けたので、その WebRTC 接続を閉じる。
    ClosePeer { peer_id: PeerId },
    /// ピアのミュート／画面共有状態が変わった（UI 更新用）。
    PeerStateChanged { peer: PeerInfo },
    /// サーバーからエラーが返った（UI にそのまま出せる文面）。
    ShowError { message: String },
}

/// offer を出す側の決め方。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OfferRule {
    /// 後から入った側が offer（シグナリングサーバーが入室順を保証する方式）。
    #[default]
    LaterJoiner,
    /// ピアIDの小さい側が offer（公開ブローカー方式。入室順が保証されず
    /// 同時入室があり得るため、ID順で決定的に片側だけが offer する）。
    SmallerPeerId,
}

/// 1つの部屋に対するクライアント側の状態。
#[derive(Debug, Default)]
pub struct CallSession {
    self_id: Option<PeerId>,
    room: Option<RoomCode>,
    peers: BTreeMap<PeerId, PeerInfo>,
    muted: bool,
    sharing: bool,
    offer_rule: OfferRule,
}

impl CallSession {
    pub fn new() -> Self {
        Self::default()
    }

    /// 入室リクエストを作る。表示名とルームコードはここで検証する。
    pub fn join_message(
        room_code: &str,
        display_name: &str,
    ) -> Result<ClientMessage, ProtocolError> {
        Ok(ClientMessage::Join {
            room: RoomCode::parse(room_code)?,
            display_name: validate_display_name(display_name)?,
        })
    }

    pub fn set_offer_rule(&mut self, rule: OfferRule) {
        self.offer_rule = rule;
    }

    fn should_offer_to(&self, peer_id: &str) -> bool {
        match self.offer_rule {
            OfferRule::LaterJoiner => true,
            OfferRule::SmallerPeerId => self
                .self_id
                .as_deref()
                .map(|me| me < peer_id)
                .unwrap_or(false),
        }
    }

    pub fn is_joined(&self) -> bool {
        self.self_id.is_some()
    }

    pub fn self_id(&self) -> Option<&PeerId> {
        self.self_id.as_ref()
    }

    pub fn room(&self) -> Option<&RoomCode> {
        self.room.as_ref()
    }

    /// 自分以外の参加者（PeerId 順で安定しているので UI 表示がぶれない）。
    pub fn peers(&self) -> impl Iterator<Item = &PeerInfo> {
        self.peers.values()
    }

    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    pub fn is_muted(&self) -> bool {
        self.muted
    }

    pub fn is_sharing(&self) -> bool {
        self.sharing
    }

    /// ミュート切り替え。状態が変わったときだけサーバーへ送る文を返す。
    pub fn set_muted(&mut self, muted: bool) -> Option<ClientMessage> {
        if self.muted == muted {
            return None;
        }
        self.muted = muted;
        Some(ClientMessage::SetMute { muted })
    }

    /// 画面共有の開始／停止。状態が変わったときだけ送る文を返す。
    pub fn set_sharing(&mut self, sharing: bool) -> Option<ClientMessage> {
        if self.sharing == sharing {
            return None;
        }
        self.sharing = sharing;
        Some(ClientMessage::SetSharing { sharing })
    }

    /// 退出する。ローカル状態を空に戻し、サーバーへ送る文を返す。
    pub fn leave(&mut self) -> ClientMessage {
        self.self_id = None;
        self.room = None;
        self.peers.clear();
        self.muted = false;
        self.sharing = false;
        ClientMessage::Leave
    }

    /// サーバーからのメッセージを処理し、次にやることを返す。
    pub fn handle(&mut self, message: ServerMessage) -> Vec<SessionAction> {
        match message {
            ServerMessage::Joined {
                peer_id,
                room,
                peers,
            } => {
                self.self_id = Some(peer_id);
                self.room = Some(room);
                self.peers.clear();
                // 既定は後から入った自分が先行ピア全員へ offer。
                // SmallerPeerId では ID の小さい側だけが offer する。
                let mut actions = Vec::new();
                for peer in peers {
                    // 人数上限の防御層: 輸送側（MQTT の同時入室競合等）で
                    // 上限を超えて届いても、mesh は最大人数までに抑える。
                    // 自分を含めて MAX_PEERS_PER_ROOM 人まで。
                    if self.peers.len() >= MAX_PEERS_PER_ROOM.saturating_sub(1) {
                        break;
                    }
                    if Some(&peer.peer_id) == self.self_id.as_ref()
                        || self.peers.contains_key(&peer.peer_id)
                    {
                        continue;
                    }
                    let to = peer.peer_id.clone();
                    let offer = self.should_offer_to(&to);
                    self.peers.insert(peer.peer_id.clone(), peer);
                    if offer {
                        actions.push(SessionAction::CreateOffer { to });
                    }
                }
                actions
            }
            ServerMessage::PeerJoined { peer } => {
                if Some(&peer.peer_id) == self.self_id.as_ref()
                    || self.peers.contains_key(&peer.peer_id)
                    // 満員（自分含め上限）なら新規ピアは受け付けない。
                    // 後着側は輸送側の再確認で自ら退出する想定で、
                    // ここでは接続を作らないことで上限を守る。
                    || self.peers.len() >= MAX_PEERS_PER_ROOM.saturating_sub(1)
                {
                    return Vec::new();
                }
                self.peers.insert(peer.peer_id.clone(), peer.clone());
                // 既定は offer が相手（後から入った側）から来るので待つ。
                // SmallerPeerId では自分の ID が小さい時だけ自分が offer する。
                if self.offer_rule == OfferRule::SmallerPeerId
                    && self.should_offer_to(&peer.peer_id)
                {
                    vec![
                        SessionAction::PeerJoined { peer: peer.clone() },
                        SessionAction::CreateOffer {
                            to: peer.peer_id.clone(),
                        },
                    ]
                } else {
                    vec![SessionAction::PeerJoined { peer }]
                }
            }
            ServerMessage::PeerLeft { peer_id } => {
                if self.peers.remove(&peer_id).is_some() {
                    vec![SessionAction::ClosePeer { peer_id }]
                } else {
                    Vec::new()
                }
            }
            ServerMessage::Signal { from, payload } => {
                // 知らないピアからのシグナルは捨てる（退出済み等）。
                if self.peers.contains_key(&from) {
                    vec![SessionAction::DeliverSignal { from, payload }]
                } else {
                    Vec::new()
                }
            }
            ServerMessage::PeerState {
                peer_id,
                muted,
                sharing,
            } => match self.peers.get_mut(&peer_id) {
                Some(peer) => {
                    peer.muted = muted;
                    peer.sharing = sharing;
                    vec![SessionAction::PeerStateChanged { peer: peer.clone() }]
                }
                None => Vec::new(),
            },
            ServerMessage::Error { message, .. } => {
                vec![SessionAction::ShowError { message }]
            }
            ServerMessage::Pong => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: &str, name: &str) -> PeerInfo {
        PeerInfo {
            peer_id: id.to_string(),
            display_name: name.to_string(),
            muted: false,
            sharing: false,
        }
    }

    fn joined_session() -> CallSession {
        let mut session = CallSession::new();
        let actions = session.handle(ServerMessage::Joined {
            peer_id: "peer-2".to_string(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers: vec![peer("peer-1", "あお")],
        });
        assert_eq!(
            actions,
            vec![SessionAction::CreateOffer {
                to: "peer-1".to_string()
            }]
        );
        session
    }

    #[test]
    fn join_message_validates_input() {
        assert!(CallSession::join_message("kotori", " あお ").is_ok());
        assert!(CallSession::join_message("ab", "あお").is_err());
        assert!(CallSession::join_message("KOTORI", "  ").is_err());
    }

    #[test]
    fn later_joiner_offers_to_everyone_already_there() {
        let mut session = CallSession::new();
        let actions = session.handle(ServerMessage::Joined {
            peer_id: "peer-3".to_string(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers: vec![peer("peer-1", "あお"), peer("peer-2", "友達")],
        });
        assert_eq!(actions.len(), 2);
        assert!(session.is_joined());
        assert_eq!(session.peer_count(), 2);
    }

    #[test]
    fn existing_peer_waits_for_offer_from_newcomer() {
        let mut session = joined_session();
        let actions = session.handle(ServerMessage::PeerJoined {
            peer: peer("peer-3", "友達2"),
        });
        // 自分からは offer を出さない（相手が出す）
        assert!(matches!(
            actions.as_slice(),
            [SessionAction::PeerJoined { .. }]
        ));
        assert_eq!(session.peer_count(), 2);
        // 重複通知は無視
        assert!(session
            .handle(ServerMessage::PeerJoined {
                peer: peer("peer-3", "友達2"),
            })
            .is_empty());
    }

    #[test]
    fn signal_only_delivered_from_known_peer() {
        let mut session = joined_session();
        let offer = SignalPayload::Offer {
            sdp: "v=0".to_string(),
        };
        let actions = session.handle(ServerMessage::Signal {
            from: "peer-1".to_string(),
            payload: offer.clone(),
        });
        assert_eq!(
            actions,
            vec![SessionAction::DeliverSignal {
                from: "peer-1".to_string(),
                payload: offer.clone(),
            }]
        );
        assert!(session
            .handle(ServerMessage::Signal {
                from: "peer-99".to_string(),
                payload: offer,
            })
            .is_empty());
    }

    #[test]
    fn peer_left_closes_connection_once() {
        let mut session = joined_session();
        assert_eq!(
            session.handle(ServerMessage::PeerLeft {
                peer_id: "peer-1".to_string(),
            }),
            vec![SessionAction::ClosePeer {
                peer_id: "peer-1".to_string(),
            }]
        );
        assert!(session
            .handle(ServerMessage::PeerLeft {
                peer_id: "peer-1".to_string(),
            })
            .is_empty());
        assert_eq!(session.peer_count(), 0);
    }

    #[test]
    fn peer_state_and_local_toggles() {
        let mut session = joined_session();
        let actions = session.handle(ServerMessage::PeerState {
            peer_id: "peer-1".to_string(),
            muted: true,
            sharing: true,
        });
        match &actions[..] {
            [SessionAction::PeerStateChanged { peer }] => {
                assert!(peer.muted && peer.sharing);
            }
            other => panic!("unexpected: {other:?}"),
        }
        // 同じ状態への切り替えでは何も送らない
        assert_eq!(session.set_muted(false), None);
        assert_eq!(
            session.set_muted(true),
            Some(ClientMessage::SetMute { muted: true })
        );
        assert_eq!(
            session.set_sharing(true),
            Some(ClientMessage::SetSharing { sharing: true })
        );
    }

    #[test]
    fn smaller_peer_id_rule_offers_exactly_once() {
        // 同時入室: 両者が相手を PeerJoined で見ても offer は片側だけ。
        let mut a = CallSession::new();
        a.set_offer_rule(OfferRule::SmallerPeerId);
        a.handle(ServerMessage::Joined {
            peer_id: "peer-a".into(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers: vec![],
        });
        let actions = a.handle(ServerMessage::PeerJoined {
            peer: peer("peer-b", "友達"),
        });
        assert!(actions
            .iter()
            .any(|x| matches!(x, SessionAction::CreateOffer { .. })));

        let mut b = CallSession::new();
        b.set_offer_rule(OfferRule::SmallerPeerId);
        // b が先行ピア a を見て入室しても offer しない（a が出す）。
        let actions = b.handle(ServerMessage::Joined {
            peer_id: "peer-b".into(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers: vec![peer("peer-a", "あお")],
        });
        assert!(actions.is_empty());
        assert_eq!(b.peer_count(), 1);
    }

    #[test]
    fn room_capacity_is_enforced_in_session() {
        // 同時入室の競合で上限超えの PeerJoined が届いても mesh は増えない。
        let mut session = CallSession::new();
        session.handle(ServerMessage::Joined {
            peer_id: "me".into(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers: vec![],
        });
        for i in 0..(MAX_PEERS_PER_ROOM + 3) {
            session.handle(ServerMessage::PeerJoined {
                peer: peer(&format!("peer-{i}"), "友達"),
            });
        }
        assert_eq!(session.peer_count(), MAX_PEERS_PER_ROOM - 1);

        // Joined の既存ピア一覧が上限超えでも切り捨てる。
        let mut session = CallSession::new();
        let many: Vec<PeerInfo> = (0..MAX_PEERS_PER_ROOM + 2)
            .map(|i| peer(&format!("peer-{i}"), "友達"))
            .collect();
        session.handle(ServerMessage::Joined {
            peer_id: "me".into(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers: many,
        });
        assert_eq!(session.peer_count(), MAX_PEERS_PER_ROOM - 1);
    }

    #[test]
    fn leave_resets_session() {
        let mut session = joined_session();
        session.set_muted(true);
        assert_eq!(session.leave(), ClientMessage::Leave);
        assert!(!session.is_joined());
        assert_eq!(session.peer_count(), 0);
        assert!(!session.is_muted());
    }
}

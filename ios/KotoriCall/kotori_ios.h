// Kotori Call Rust コア（crates/kotori-ios）の C ABI。
// 実装は crates/kotori-ios/src/lib.rs。Swift からは
// Kotori-Bridging-Header.h 経由で読み込む。
#ifndef KOTORI_IOS_H
#define KOTORI_IOS_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/// 疎通確認用バージョン文字列（例: "kotori-core 1.0.0-beta.1"）。
/// 返った文字列は kotori_free_string で解放すること。
char *kotori_version(void);

/// 「部屋を作る」用のランダムなルームコード（6文字）。
/// 返った文字列は kotori_free_string で解放すること。
char *kotori_generate_room_code(void);

/// 部屋へ入る。接続完了（または失敗）までブロックする（最大15秒）ので、
/// バックグラウンドキューから呼ぶこと。
/// server_url は "ws://host:8080/ws" 形式。成功したら true。
bool kotori_join_room(const char *server_url, const char *room_code,
                      const char *display_name);

/// 部屋から出る。少しブロックするのでバックグラウンド推奨。
void kotori_leave_room(void);

void kotori_set_muted(bool muted);

/// 画面共有の開始/停止を伝える（フレーム送信とは別）。
/// iOS で実際に画面フレームを取るには ReplayKit の
/// Broadcast Upload Extension が別途必要（ios/README.md 参照）。
void kotori_set_sharing(bool sharing);

/// マイクPCM（48kHz モノラル PCM16）を送る。
void kotori_send_audio_pcm(const int16_t *pcm, size_t len);

/// 画面フレーム（BGRA、width*height*4 バイト）を送る。60fps上限で間引かれる。
void kotori_send_screen_bgra(const uint8_t *bgra, size_t len, uint32_t width,
                             uint32_t height);

/// 再生用PCM（48kHz モノラル）を out へ最大 capacity サンプル書き、
/// 書いたサンプル数を返す。無ければ 0。
size_t kotori_poll_audio_pcm(int16_t *out, size_t capacity);

/// Rust側で入室中か。サーバー切断時にUIを未接続へ戻す同期用。
bool kotori_is_joined(void);

/// 参加者・発話・接続状態の表示用文字列。
/// 返った文字列は kotori_free_string で解放すること。
char *kotori_status_text(void);

/// 最新の相手画面RGBAを取り出す。新しいフレームが無ければ NULL を返し、
/// out_width / out_height / out_len には 0 を書く（NULL ポインタ可）。
/// 返ったバッファは kotori_free_buffer(ptr, len) で解放すること。
uint8_t *kotori_poll_video_frame(uint32_t *out_width, uint32_t *out_height,
                                 size_t *out_len);

/// kotori_poll_video_frame のバッファを解放する。
void kotori_free_buffer(uint8_t *ptr, size_t len);

/// このライブラリが返した文字列を解放する。NULL 可。
void kotori_free_string(char *ptr);

#ifdef __cplusplus
}
#endif

#endif /* KOTORI_IOS_H */

#!/usr/bin/env bash
# Kotori Call Android 署名鍵を1回だけ作るスクリプト。
#
# なぜ必要か:
#   CI は毎回まっさらな環境なので、既定のデバッグ鍵だとビルドごとに
#   署名が変わり、新しい apk を既存インストールへ上書きできない。
#   同じ鍵で署名し続ければ上書きインストールできる。
#
# なぜリポジトリに鍵を置かないか:
#   このリポジトリは公開されている。秘密鍵を置くと誰でも同じ署名の
#   apk を作れ、既存アプリへデータ引き継ぎで上書きするなりすましが
#   できる。公開した鍵は取り消せず、変えればまた上書きできなくなる。
#   だから鍵は GitHub Actions の Secrets にだけ置く。
#
# 使い方:
#   bash scripts/make-android-signing-key.sh
#   → kotori-signing.keystore と kotori-signing.keystore.b64 ができる
#   → GitHub リポジトリ Settings > Secrets and variables > Actions に
#     次の4つを登録する（値は画面に出さずファイルからコピーする）:
#       KOTORI_KEYSTORE_BASE64    … .b64 ファイルの中身
#       KOTORI_KEYSTORE_PASSWORD  … ここで決めたパスワード
#       KOTORI_KEY_ALIAS          … kotori
#       KOTORI_KEY_PASSWORD       … 同じパスワード
#   → keystore ファイルとパスワードは安全な場所にバックアップする。
#     無くすと二度と同じ署名で作れず、全員アンインストールが必要になる。
#   → .keystore / .b64 は絶対にコミットしない（.gitignore 済みだが注意）。
set -euo pipefail

OUT="${1:-kotori-signing.keystore}"
ALIAS="${KOTORI_KEY_ALIAS:-kotori}"

if [ -e "$OUT" ]; then
  echo "既に $OUT があります。鍵を作り直すと署名が変わって上書きできなくなるので中止します。" >&2
  echo "本当に作り直す場合だけ、古い鍵を退避してから再実行してください。" >&2
  exit 1
fi
if ! command -v keytool >/dev/null 2>&1; then
  echo "keytool が見つかりません。JDK 17 を入れてから再実行してください。" >&2
  exit 1
fi

# パスワードは環境変数か対話入力。画面・履歴に残さない。
PASSWORD="${KOTORI_KEYSTORE_PASSWORD:-}"
if [ -z "$PASSWORD" ]; then
  read -r -s -p "署名鍵のパスワード（6文字以上、忘れないもの）: " PASSWORD
  echo
  read -r -s -p "もう一度: " PASSWORD2
  echo
  if [ "$PASSWORD" != "$PASSWORD2" ]; then
    echo "パスワードが一致しません。" >&2
    exit 1
  fi
fi
if [ "${#PASSWORD}" -lt 6 ]; then
  echo "パスワードは6文字以上にしてください。" >&2
  exit 1
fi

# 25年有効。期限切れで署名できなくなる事故を避ける。
keytool -genkeypair \
  -keystore "$OUT" \
  -storetype PKCS12 \
  -alias "$ALIAS" \
  -keyalg RSA -keysize 2048 \
  -validity 9125 \
  -dname "CN=Kotori Call" \
  -storepass "$PASSWORD" \
  -keypass "$PASSWORD"
chmod 600 "$OUT"

# Secrets 登録用に base64 化する（改行なし）。
if base64 --help 2>&1 | grep -q -- '-w'; then
  base64 -w 0 "$OUT" >"$OUT.b64"
else
  base64 "$OUT" | tr -d '\n' >"$OUT.b64"
fi
chmod 600 "$OUT.b64"

echo
echo "できました: $OUT / $OUT.b64"
echo "次に GitHub の Settings > Secrets and variables > Actions へ登録:"
echo "  KOTORI_KEYSTORE_BASE64    = $OUT.b64 の中身"
echo "  KOTORI_KEYSTORE_PASSWORD  = いま決めたパスワード"
echo "  KOTORI_KEY_ALIAS          = $ALIAS"
echo "  KOTORI_KEY_PASSWORD       = いま決めたパスワード"
echo "登録できたら $OUT とパスワードを安全な場所にバックアップし、"
echo "この2ファイルはコミットしないでください（公開鍵ではなく秘密鍵です）。"

# Kotori Call Android メモ

## apk の更新で「インストールできません」になったら

CI ビルドの apk は、署名鍵（下記）が登録されるまではビルドごとに
署名が変わります。署名が違う apk は既存アプリへ上書きできないので、
その場合は**旧版を一度アンインストールしてから**新しい apk を
入れてください（部屋コード等の保存データは無いので消えるものは
ありません）。

署名鍵を登録すれば、以後は上書きインストールできるようになります。
ただし登録直後の1回だけは、それまでのデバッグ署名と違うため
やはりアンインストールが必要です。

## 署名鍵を固定する（1回だけの作業）

固定デバッグ鍵をリポジトリに置く方法は採りません。このリポジトリは
公開されており、秘密鍵を置くと誰でも同じ署名の apk を作れて、
既存アプリへデータ引き継ぎで上書きするなりすましが可能になります。
公開した鍵は取り消せず、変えれば結局また上書きできなくなります。

代わりに GitHub Actions の Secrets に鍵を置きます。

1. JDK 17 のある環境で鍵を作る:

   ```sh
   bash scripts/make-android-signing-key.sh
   ```

2. GitHub リポジトリの Settings > Secrets and variables > Actions に
   次の4つを登録する:

   | Secret 名 | 値 |
   |---|---|
   | `KOTORI_KEYSTORE_BASE64` | `kotori-signing.keystore.b64` の中身 |
   | `KOTORI_KEYSTORE_PASSWORD` | 鍵を作る時に決めたパスワード |
   | `KOTORI_KEY_ALIAS` | `kotori` |
   | `KOTORI_KEY_PASSWORD` | 同じパスワード |

3. ワークフロー（`.github/workflows/build-android.yml`）のビルド
   ステップに env で渡す:

   ```yaml
       - name: Build APK (script)
         env:
           KOTORI_KEYSTORE_BASE64: ${{ secrets.KOTORI_KEYSTORE_BASE64 }}
           KOTORI_KEYSTORE_PASSWORD: ${{ secrets.KOTORI_KEYSTORE_PASSWORD }}
           KOTORI_KEY_ALIAS: ${{ secrets.KOTORI_KEY_ALIAS }}
           KOTORI_KEY_PASSWORD: ${{ secrets.KOTORI_KEY_PASSWORD }}
         run: bash scripts/build-android.sh
   ```

4. `kotori-signing.keystore` とパスワードを安全な場所に
   バックアップする。無くすと二度と同じ署名で作れず、全員
   アンインストールが必要になります。鍵ファイルは絶対に
   コミットしないでください（`.gitignore` 済み）。

登録後は CI ログの `APK signing certificate` の SHA-256 が毎回
同じ値になります。変わっていたら配る前に止めてください。
Secrets 未登録の間は CI ログに警告が出ます。

手元ビルドで同じ鍵を使いたい場合は `android/keystore.properties`
（`.gitignore` 済み）に `storeFile` / `storePassword` / `keyAlias` /
`keyPassword` を書いてください。

## 音声の出力先（スピーカー / Bluetooth / 有線）

- 通話中は「🔊 出力: …」ボタンでスピーカーとイヤホン系を切り替え
  られます。
- Bluetooth / 有線イヤホンを通話中に接続すると自動でそちらへ、
  外すとスピーカーへ戻ります。
- Bluetooth イヤホンではマイクもイヤホン側になります（SCO）。
  Android 12+ では初回に Bluetooth 接続の許可を求めます。
  拒否した場合はスピーカーのままになります。

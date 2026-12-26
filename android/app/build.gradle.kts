import java.io.File
import java.util.Properties

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// ---- 署名（上書きインストール問題の対策）----
// CIランナーは毎回まっさらなので、既定デバッグ鍵だとビルドごとに署名が
// 変わり、既存インストールへ上書きできない（アンインストールが必要）。
// 固定デバッグ鍵をリポジトリに置く方法は採らない: 公開リポジトリでは
// 誰でも同じ署名のAPKを作れ、既存アプリへデータ引き継ぎで上書きする
// なりすましが可能になる。公開した秘密鍵は取り消せず、変えれば結局
// また上書きできなくなる。
// 代わりに鍵はリポジトリ外から渡す:
//   CI:   GitHub Actions Secrets → scripts/build-android.sh が環境変数
//         KOTORI_KEYSTORE_PATH / KOTORI_KEYSTORE_PASSWORD /
//         KOTORI_KEY_ALIAS / KOTORI_KEY_PASSWORD で渡す
//   手元: android/keystore.properties（.gitignore済み）に
//         storeFile / storePassword / keyAlias / keyPassword
// 鍵の作り方は scripts/make-android-signing-key.sh と android/README.md。
// 鍵が無ければ従来どおり自動生成デバッグ鍵（更新時は要アンインストール）。
val keystorePropsFile = rootProject.file("keystore.properties")
val keystoreProps = Properties().apply {
    if (keystorePropsFile.isFile) {
        keystorePropsFile.inputStream().use { load(it) }
    }
}

fun signingValue(envName: String, propName: String): String? =
    System.getenv(envName)?.takeIf { it.isNotBlank() }
        ?: keystoreProps.getProperty(propName)?.takeIf { it.isNotBlank() }

val fixedKeystorePath = signingValue("KOTORI_KEYSTORE_PATH", "storeFile")
val fixedKeystorePassword = signingValue("KOTORI_KEYSTORE_PASSWORD", "storePassword")
val fixedKeyAlias = signingValue("KOTORI_KEY_ALIAS", "keyAlias") ?: "kotori"
val fixedKeyPassword = signingValue("KOTORI_KEY_PASSWORD", "keyPassword")
    ?: fixedKeystorePassword

fun resolveKeystoreFile(path: String): File =
    File(path).let { if (it.isAbsolute) it else rootProject.file(it.path) }

// 鍵の場所だけ渡されて実体/パスワードが無い場合は、黙って別署名の
// APKを作らず落とす（署名が変わったことに気付かず配るのが一番困る）。
if (fixedKeystorePath != null) {
    val keystoreFile = resolveKeystoreFile(fixedKeystorePath)
    if (!keystoreFile.isFile) {
        throw GradleException(
            "署名鍵が見つかりません: ${keystoreFile.path}。" +
                "Secrets / keystore.properties の設定を確認してください"
        )
    }
    if (fixedKeystorePassword == null) {
        throw GradleException(
            "署名鍵のパスワードがありません。KOTORI_KEYSTORE_PASSWORD（CI）" +
                "か keystore.properties の storePassword（手元）を設定してください"
        )
    }
}

// versionCodeはCI実行番号等から上げられるようにする（古い版の誤配布防止）。
val appVersionCode = System.getenv("KOTORI_VERSION_CODE")
    ?.toIntOrNull()?.takeIf { it > 0 } ?: 10000

android {
    namespace = "app.kotoricall"
    // compileSdk 34 でビルドしつつ、minSdk 28 = Android 9 (MediaPad M5) で動かす。
    compileSdk = 34

    defaultConfig {
        applicationId = "app.kotoricall"
        minSdk = 28
        targetSdk = 34
        versionCode = appVersionCode
        versionName = "1.0.0-beta.1"

        // MediaPad M5 (Kirin 960) は arm64。APKを軽くするため arm64-v8a のみ。
        ndk {
            abiFilters += "arm64-v8a"
        }
    }

    signingConfigs {
        if (fixedKeystorePath != null) {
            create("kotoriFixed") {
                storeFile = resolveKeystoreFile(fixedKeystorePath)
                storePassword = fixedKeystorePassword
                keyAlias = fixedKeyAlias
                keyPassword = fixedKeyPassword
            }
        }
    }

    buildTypes {
        debug {
            // 固定鍵があればdebug APKもそれで署名し、CIごとに署名が
            // 変わらない＝上書きインストールできるようにする。
            if (fixedKeystorePath != null) {
                signingConfig = signingConfigs.getByName("kotoriFixed")
            }
        }
        release {
            isMinifyEnabled = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
            if (fixedKeystorePath != null) {
                signingConfig = signingConfigs.getByName("kotoriFixed")
            }
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }
    packaging {
        jniLibs {
            // Android 9 (MediaPad M5) で確実に .so を展開して読み込めるようにする。
            useLegacyPackaging = true
        }
    }
    // Rust の .so は CI / 手元ビルドで app/src/main/jniLibs/arm64-v8a/ に置く。
    // 手順は README の「APKのビルド」を参照。
}

dependencies {
    // 軽量さ優先: Compose は使わず、素の Android View + Kotlin のみ。
    implementation("androidx.core:core-ktx:1.13.1")
}

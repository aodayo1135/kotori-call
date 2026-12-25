plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "app.kotoricall"
    // compileSdk 34 でビルドしつつ、minSdk 28 = Android 9 (MediaPad M5) で動かす。
    compileSdk = 34

    defaultConfig {
        applicationId = "app.kotoricall"
        minSdk = 28
        targetSdk = 34
        versionCode = 1
        versionName = "0.1.0"

        // MediaPad M5 (Kirin 960) は arm64。APKを軽くするため arm64-v8a のみ。
        ndk {
            abiFilters += "arm64-v8a"
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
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

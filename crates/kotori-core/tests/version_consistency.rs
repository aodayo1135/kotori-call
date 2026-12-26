//! バージョン表記のズレ検出。
//!
//! 正は Cargo.toml の workspace version（= このクレートの
//! CARGO_PKG_VERSION）。Android / iOS / ブラウザ版 / README の
//! ハードコード表記が古いまま配布されないよう、CI で落とす。

use std::path::PathBuf;

fn repo_file(rel: &str) -> String {
    // crates/kotori-core -> リポジトリルート
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let path = root.join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} を読めません: {e}", path.display()))
}

#[test]
fn version_is_consistent_everywhere() {
    let v = env!("CARGO_PKG_VERSION");
    // iOS MARKETING_VERSION は Apple の制約で数字とドットのみ
    // （1.0.0-beta.1 → 1.0.0）。beta 表記は表示とファイル名で出す。
    let marketing = v.split('-').next().unwrap_or(v);
    let checks: &[(&str, String)] = &[
        (
            "android/app/build.gradle.kts",
            format!("versionName = \"{v}\""),
        ),
        (
            "ios/KotoriCall.xcodeproj/project.pbxproj",
            format!("MARKETING_VERSION = {marketing};"),
        ),
        ("crates/kotori-ios/Cargo.toml", format!("version = \"{v}\"")),
        (
            "android/app/src/main/java/app/kotoricall/MainActivity.kt",
            format!("Kotori Call v{v}"),
        ),
        (
            "ios/KotoriCall/ContentView.swift",
            format!("Kotori Call v{v}"),
        ),
        ("web/index.html", format!("Kotori Call v{v}")),
        ("README.md", format!("# Kotori Call v{v}")),
        ("README.md", format!("kotori-call-v{v}-windows-x64.exe")),
        ("README.md", format!("kotori-call-v{v}-android-arm64.apk")),
        ("README.md", format!("kotori-call-v{v}-ios.ipa")),
    ];
    for (rel, needle) in checks {
        let text = repo_file(rel);
        assert!(
            text.contains(needle.as_str()),
            "{rel} にバージョン表記 {needle:?} がありません（現在 v{v}）"
        );
    }
}

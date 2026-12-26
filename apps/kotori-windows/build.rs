//! Windows exe に小鳥と巣のアイコンとバージョン情報を埋め込む。
//! .ico はバイナリをリポジトリに置かず、ここで生成する（軽く・差分も小さい）。

fn main() {
    // アイコン生成コードやバージョン（Cargo.toml）が変わったら埋め直す。
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    #[cfg(windows)]
    embed_windows_resources();
}

/// アイコン＋バージョン情報を exe に埋め込む。
/// 失敗したら警告で流さずビルド自体を失敗させる。アイコン無し・
/// バージョン情報無しの exe が黙って配布される方が困るため。
#[cfg(windows)]
fn embed_windows_resources() {
    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    let ico_path = std::path::Path::new(&out).join("kotori.ico");
    std::fs::write(&ico_path, make_ico()).expect("write ico");
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "1.0.0-beta.1".to_string());
    let mut res = winresource::WindowsResource::new();
    res.set_icon(ico_path.to_str().expect("ico path"));
    // Explorer のプロパティ「詳細」に出る情報。文字列は rc.exe の
    // コードページ問題を避けるため ASCII にしておく。
    res.set("ProductName", "Kotori Call");
    res.set(
        "FileDescription",
        "Kotori Call - lightweight voice call and screen sharing",
    );
    res.set("InternalName", "kotori-call");
    res.set(
        "OriginalFilename",
        &format!("kotori-call-v{version}-windows-x64.exe"),
    );
    res.set("ProductVersion", &version);
    res.set("FileVersion", &version);
    let packed = pack_version(&version);
    res.set_version_info(winresource::VersionInfo::FILEVERSION, packed);
    res.set_version_info(winresource::VersionInfo::PRODUCTVERSION, packed);
    if let Err(e) = res.compile() {
        panic!("Windowsリソース（アイコン／バージョン情報）の埋め込みに失敗しました: {e}");
    }
}

/// "1.0.0-beta.1" のようなバージョン文字列を VERSIONINFO の u64 形式
/// （major<<48 | minor<<32 | patch<<16）に詰める。
/// プレリリース表記（"1.0.0-beta.1-beta"）の末尾は数字部分だけ使う。
#[cfg_attr(not(windows), allow(dead_code))]
fn pack_version(version: &str) -> u64 {
    let mut parts = [0u64; 3];
    for (i, component) in version.split('.').take(3).enumerate() {
        let digits: String = component
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        parts[i] = digits.parse().unwrap_or(0);
    }
    (parts[0] << 48) | (parts[1] << 32) | (parts[2] << 16)
}

/// 64x64・32bpp の ICO（BMP形式）を生成する。配色は本体に寄せた生成り/葉っぱ/巣。
#[cfg(windows)]
fn make_ico() -> Vec<u8> {
    let size: i32 = 64;
    // BGRA、下から上の行順（BMP仕様）
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in (0..size).rev() {
        for x in 0..size {
            let (r, g, b, a) = pixel(x, y);
            pixels.extend_from_slice(&[b, g, r, a]);
        }
    }
    let mask_row = ((size + 31) / 32 * 4) as usize;
    let mask = vec![0u8; mask_row * size as usize];
    let bmp_size = 40 + pixels.len() + mask.len();

    let mut ico = Vec::new();
    ico.extend_from_slice(&0u16.to_le_bytes()); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    ico.extend_from_slice(&1u16.to_le_bytes()); // count
    ico.push(size as u8); // width
    ico.push(size as u8); // height
    ico.push(0); // colors
    ico.push(0); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // planes
    ico.extend_from_slice(&32u16.to_le_bytes()); // bpp
    ico.extend_from_slice(&(bmp_size as u32).to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes()); // offset
                                                 // BITMAPINFOHEADER（高さは XOR+AND マスク分で2倍）
    ico.extend_from_slice(&40u32.to_le_bytes());
    ico.extend_from_slice(&size.to_le_bytes());
    ico.extend_from_slice(&(size * 2).to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&32u16.to_le_bytes());
    ico.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    ico.extend_from_slice(&((pixels.len() + mask.len()) as u32).to_le_bytes());
    ico.extend_from_slice(&[0u8; 16]);
    ico.extend_from_slice(&pixels);
    ico.extend_from_slice(&mask);
    ico
}

#[cfg(windows)]
fn pixel(x: i32, y: i32) -> (u8, u8, u8, u8) {
    let cream = (250, 246, 238, 255);
    let leaf = (95, 122, 94, 255);
    let nest = (166, 124, 82, 255);
    let ink = (46, 42, 38, 255);
    let beak = (217, 164, 65, 255);
    let (dx, dy) = (x - 32, y - 32);
    if dx * dx + dy * dy > 30 * 30 {
        return (0, 0, 0, 0);
    }
    let mut c = cream;
    let nest_e = ((x - 32) as f32 / 20.0).powi(2) + ((y - 42) as f32 / 9.0).powi(2);
    if nest_e <= 1.0 && y >= 40 {
        c = nest;
    }
    let body = ((x - 30) as f32 / 13.0).powi(2) + ((y - 34) as f32 / 11.0).powi(2);
    let head = (x - 40).pow(2) + (y - 24).pow(2);
    if body <= 1.0 || head <= 81 {
        c = leaf;
    }
    let belly = ((x - 33) as f32 / 8.0).powi(2) + ((y - 38) as f32 / 7.0).powi(2);
    if belly <= 1.0 {
        c = cream;
    }
    if (x - 43).pow(2) + (y - 22).pow(2) <= 4 {
        c = ink;
    }
    if (48..=53).contains(&x) && (y - 25).abs() <= 53 - x {
        c = beak;
    }
    c
}

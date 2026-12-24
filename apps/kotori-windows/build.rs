//! Windows exe に小鳥と巣のアイコンを埋め込む。
//! .ico はバイナリをリポジトリに置かず、ここで生成する（軽く・差分も小さい）。

fn main() {
    #[cfg(windows)]
    {
        let out = std::env::var("OUT_DIR").expect("OUT_DIR");
        let ico_path = std::path::Path::new(&out).join("kotori.ico");
        std::fs::write(&ico_path, make_ico()).expect("write ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon(ico_path.to_str().expect("ico path"));
        if let Err(e) = res.compile() {
            println!("cargo:warning=icon embed failed: {e}");
        }
    }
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

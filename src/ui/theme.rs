//! Colors of the (for now only) dark theme.

use gpui::Rgba;

const fn hex(rgb: u32) -> Rgba {
    hexa(rgb, 1.0)
}

const fn hexa(rgb: u32, alpha: f32) -> Rgba {
    Rgba {
        r: ((rgb >> 16) & 0xff) as f32 / 255.0,
        g: ((rgb >> 8) & 0xff) as f32 / 255.0,
        b: (rgb & 0xff) as f32 / 255.0,
        a: alpha,
    }
}

pub const APP_BG: Rgba = hex(0x0d0f13);
pub const SIDEBAR_BG: Rgba = hex(0x0f1216);
pub const LIST_BG: Rgba = hex(0x13161b);
pub const READER_BG: Rgba = hex(0x171a20);
pub const INPUT_BG: Rgba = hex(0x0d0f13);

pub const BORDER: Rgba = hex(0x23272f);
pub const BORDER_SUBTLE: Rgba = hex(0x1b1f26);

pub const TEXT: Rgba = hex(0xd7dbe2);
pub const TEXT_STRONG: Rgba = hex(0xf3f5f8);
pub const TEXT_MUTED: Rgba = hex(0x8a93a3);
pub const TEXT_FAINT: Rgba = hex(0x5b6372);

pub const ACCENT: Rgba = hex(0x7c8cff);
pub const STAR: Rgba = hex(0xf5c542);
pub const ERROR: Rgba = hex(0xf87171);
/// Dims the window behind a dialog.
pub const OVERLAY: Rgba = hexa(0x000000, 0.55);
pub const TEXT_SELECTION: Rgba = hexa(0x7c8cff, 0.35);

pub const ROW_HOVER: Rgba = hex(0x191d24);
pub const ROW_SELECTED: Rgba = hex(0x1f2537);
pub const FOLDER_ACTIVE: Rgba = hex(0x1d2230);

pub const KEYCAP_BG: Rgba = hex(0x1c2028);
pub const KEYCAP_BORDER: Rgba = hex(0x2b303a);
pub const QUOTE_BORDER: Rgba = hex(0x343a47);

const AVATAR_COLORS: [Rgba; 8] = [
    hex(0x5b7cfa),
    hex(0x2fb38a),
    hex(0xe0844a),
    hex(0xc062d9),
    hex(0xc9a43c),
    hex(0x4ab3d9),
    hex(0xe05a6f),
    hex(0x7fae4a),
];

/// A stable avatar color per sender.
pub fn avatar_color(key: &str) -> Rgba {
    // FNV-1a: stable across runs, unlike the std hasher.
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    AVATAR_COLORS[(hash % AVATAR_COLORS.len() as u64) as usize]
}

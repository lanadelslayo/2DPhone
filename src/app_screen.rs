//! Screens that phone apps draw themselves.
//!
//! The ViceGarage app does not draw into the phone's 512x1024 texture. It allocates a 690x1206
//! RGBA8 render target and puts that on the phone in the player's hand, while the phone's own
//! texture keeps showing the home screen. `capture.rs` copies that render target while it is in
//! use; this turns it into a frame for the 2D phone.

use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM,
};

pub const APP_W: usize = 690;
pub const APP_H: usize = 1206;

pub fn is_app_screen(d: &D3D12_RESOURCE_DESC) -> bool {
    d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && d.Width == APP_W as u64
        && d.Height as usize == APP_H
        && (d.Format == DXGI_FORMAT_R8G8B8A8_UNORM || d.Format == DXGI_FORMAT_R8G8B8A8_TYPELESS)
}

/// Nothing drawn yet but the app's black background.
pub fn is_empty(src: &[u8]) -> bool {
    src.chunks_exact(APP_W * 4)
        .step_by(6)
        .all(|row| row.chunks_exact(4).step_by(6).all(|px| px[..3].iter().all(|&c| c <= 2)))
}

/// Linear light in 1/4095 to an sRGB byte. The app's target is plain UNORM and holds linear
/// light; the overlay takes sRGB bytes, as the phone's own texture (UNORM_SRGB) has them.
fn encode() -> &'static [u8; 4096] {
    static TABLE: OnceLock<[u8; 4096]> = OnceLock::new();
    TABLE.get_or_init(|| {
        std::array::from_fn(|i| {
            let l = i as f32 / 4095.0;
            let s = if l <= 0.003_130_8 { l * 12.92 } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 };
            (s * 255.0).round().clamp(0.0, 255.0) as u8
        })
    })
}

/// Source index and the weight of the next one (0..=256) for each of `to` places.
fn steps(from: usize, to: usize) -> Vec<(usize, u32)> {
    (0..to)
        .map(|i| {
            let at = ((i as f32 + 0.5) * from as f32 / to as f32 - 0.5).clamp(0.0, (from - 1) as f32);
            let a = (at as usize).min(from - 2);
            (a, ((at - a as f32) * 256.0).round() as u32)
        })
        .collect()
}

/// Scales an `APP_W` x `APP_H` frame to `w` x `h` and encodes it as sRGB. Alpha becomes 255.
pub fn to_phone(src: &[u8], out: &mut Vec<u8>, w: usize, h: usize) {
    out.resize(w * h * 4, 0);
    if src.len() < APP_W * APP_H * 4 {
        out.fill(0);
        return;
    }
    let table = encode();
    let (xs, ys) = (steps(APP_W, w), steps(APP_H, h));
    for (row, &(y, fy)) in out.chunks_exact_mut(w * 4).zip(&ys) {
        let top = &src[y * APP_W * 4..(y + 1) * APP_W * 4];
        let low = &src[(y + 1) * APP_W * 4..(y + 2) * APP_W * 4];
        for (px, &(x, fx)) in row.chunks_exact_mut(4).zip(&xs) {
            let (a, b) = (&top[x * 4..x * 4 + 8], &low[x * 4..x * 4 + 8]);
            for c in 0..3 {
                let t = a[c] as u32 * (256 - fx) + a[c + 4] as u32 * fx;
                let l = b[c] as u32 * (256 - fx) + b[c + 4] as u32 * fx;
                // 255 * 256 * 256 at most, to 0..=4095
                let v = (t * (256 - fy) + l * fy) as u64 * 4095 / (255 * 65536);
                px[c] = table[v as usize];
            }
            px[3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_flat_colours_and_encodes_them() {
        let src: Vec<u8> = [4u8, 105, 215, 0].repeat(APP_W * APP_H);
        let mut out = Vec::new();
        to_phone(&src, &mut out, 512, 1024);
        assert_eq!(out.len(), 512 * 1024 * 4);
        for px in out.chunks_exact(4) {
            assert_eq!(px, [34, 172, 237, 255]);
        }
    }

    #[test]
    fn keeps_places_and_edges() {
        let mut src = vec![0u8; APP_W * APP_H * 4];
        for y in 0..APP_H {
            for x in APP_W / 2..APP_W {
                src[(y * APP_W + x) * 4] = 255;
            }
        }
        let mut out = Vec::new();
        to_phone(&src, &mut out, 512, 1024);
        for y in [0, 511, 1023] {
            assert_eq!(out[(y * 512) * 4], 0);
            assert_eq!(out[(y * 512 + 250) * 4], 0);
            assert_eq!(out[(y * 512 + 262) * 4], 255);
            assert_eq!(out[(y * 512 + 511) * 4], 255);
        }
    }

    #[test]
    fn empty_until_something_is_drawn() {
        let mut src: Vec<u8> = [1u8, 1, 1, 255].repeat(APP_W * APP_H);
        assert!(is_empty(&src));
        for y in 500..512 {
            for x in 300..312 {
                src[(y * APP_W + x) * 4 + 1] = 60;
            }
        }
        assert!(!is_empty(&src));
    }

    #[test]
    fn short_frame_is_blank() {
        let mut out = Vec::new();
        to_phone(&[1, 2, 3], &mut out, 8, 16);
        assert!(out.iter().all(|&b| b == 0));
    }
}

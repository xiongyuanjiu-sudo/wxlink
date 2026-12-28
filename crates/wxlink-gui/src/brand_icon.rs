//! WxLink 品牌图标唯一设计源（纯 `std`，不依赖 `egui` / Win32，供 `build.rs` 与运行时共用）。
//!
//! 设计稿就是顶栏 `draw_brand_in` 的 Logo：品牌绿圆角方块（`theme::ACCENT_SOLID`）+ 白色对话气泡
//! （内两条绿横线）。顶栏矢量绘制、`ViewportBuilder.with_icon`、窗口 `WM_SETICON`、托盘图标与
//! 嵌入 exe 的多尺寸 `.ico` 全部引用这里的几何与颜色常量，避免改了一处忘改另一处。

// 本模块同时被 `build.rs`（只用 build_ico）与 GUI 二进制（只用运行时渲染/兜底）包含，
// 各自只用其中一部分函数，因此对单侧入口关闭 dead_code 提示。
#![allow(dead_code)]

/// 设计稿基准边长（topbar 的 22px Logo）。
pub const BASE_SIZE: f32 = 22.0;

/// 品牌绿底色，与 `theme::ACCENT_SOLID` 一致（#0B844A）。
pub const BG_RGB: [u8; 3] = [11, 132, 74];
pub const FG_RGB: [u8; 3] = [255, 255, 255];

pub const CORNER_R: f32 = 6.0;
pub const BUBBLE_X0: f32 = 5.0;
pub const BUBBLE_Y0: f32 = 5.0;
pub const BUBBLE_X1: f32 = 17.0;
pub const BUBBLE_Y1: f32 = 15.0;
pub const BUBBLE_R: f32 = 3.0;
pub const LINE_STROKE: f32 = 1.5;
pub const LINE1_X1: f32 = 7.5;
pub const LINE1_X2: f32 = 14.5;
pub const LINE1_Y: f32 = 8.8;
pub const LINE2_X1: f32 = 7.5;
pub const LINE2_X2: f32 = 12.0;
pub const LINE2_Y: f32 = 12.2;

/// 嵌入 PE 资源的图标组 ID（`1 ICON "..."`），运行时 `LoadImageW` 用同一 ID 加载。
pub const ICON_RESOURCE_ID: u16 = 1;

fn sd_round_rect(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> f32 {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let hx = ((x1 - x0) * 0.5 - r).max(0.0);
    let hy = ((y1 - y0) * 0.5 - r).max(0.0);
    let qx = (x - cx).abs() - hx;
    let qy = (y - cy).abs() - hy;
    qx.max(qy).min(0.0) + qx.max(0.0).hypot(qy.max(0.0)) - r
}

fn coverage(signed_d_design: f32, px_scale: f32) -> f32 {
    (0.5 - signed_d_design * px_scale).clamp(0.0, 1.0)
}

/// 渲染指定边长的正方形 RGBA 像素（顶行在前，直 alpha 非预乘）。
pub fn render_rgba(size: usize) -> Vec<u8> {
    let n = size.max(1);
    let px_scale = n as f32 / BASE_SIZE;
    let half_stroke = LINE_STROKE * 0.5;
    let mut out = Vec::with_capacity(n * n * 4);

    for y in 0..n {
        for x in 0..n {
            let ux = (x as f32 + 0.5) / px_scale;
            let uy = (y as f32 + 0.5) / px_scale;

            let mut pr = 0.0f32;
            let mut pg = 0.0f32;
            let mut pb = 0.0f32;
            let mut pa = 0.0f32;

            let layers = [
                (
                    coverage(
                        sd_round_rect(ux, uy, 0.0, 0.0, BASE_SIZE, BASE_SIZE, CORNER_R),
                        px_scale,
                    ),
                    BG_RGB,
                ),
                (
                    coverage(
                        sd_round_rect(ux, uy, BUBBLE_X0, BUBBLE_Y0, BUBBLE_X1, BUBBLE_Y1, BUBBLE_R),
                        px_scale,
                    ),
                    FG_RGB,
                ),
                (
                    coverage(
                        sd_round_rect(
                            ux,
                            uy,
                            LINE1_X1,
                            LINE1_Y - half_stroke,
                            LINE1_X2,
                            LINE1_Y + half_stroke,
                            0.0,
                        ),
                        px_scale,
                    ),
                    BG_RGB,
                ),
                (
                    coverage(
                        sd_round_rect(
                            ux,
                            uy,
                            LINE2_X1,
                            LINE2_Y - half_stroke,
                            LINE2_X2,
                            LINE2_Y + half_stroke,
                            0.0,
                        ),
                        px_scale,
                    ),
                    BG_RGB,
                ),
            ];

            for (c, [r, g, b]) in layers {
                if c <= 0.0 {
                    continue;
                }
                let inv = 1.0 - c;
                pr = r as f32 * c + pr * inv;
                pg = g as f32 * c + pg * inv;
                pb = b as f32 * c + pb * inv;
                pa = c + pa * inv;
            }

            if pa > 1e-6 {
                out.push((pr / pa).round().clamp(0.0, 255.0) as u8);
                out.push((pg / pa).round().clamp(0.0, 255.0) as u8);
                out.push((pb / pa).round().clamp(0.0, 255.0) as u8);
                out.push((pa * 255.0).round().clamp(0.0, 255.0) as u8);
            } else {
                out.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    out
}

/// 256×256 窗口图标缓存入口（纯 `std` 签名，不直接引用 `egui`，避免 `build.rs` 包含本文件时缺 `egui`）。
///
/// 具体 `Arc<egui::IconData>` 的 `OnceLock` 缓存由 GUI 侧的 `Icon256Source` 实现提供，
/// 配置窗口每帧只 `Arc::clone` 一次，不再每帧重跑 26 万像素 `hypot` 与 256KiB 分配。
pub trait Icon256Source: Sized {
    fn shared_icon_256() -> std::sync::Arc<Self>;
}

pub fn icon_256<T: Icon256Source>() -> std::sync::Arc<T> {
    T::shared_icon_256()
}

/// 构造 ICO 单个图像的 ICONIMAGE 资源位（BITMAPINFOHEADER + XOR BGRA + DWORD 对齐 AND 掩码）。
///
/// `CreateIconFromResourceEx` 要的正是这种资源位（不带 ICONDIR/ICONDIRENTRY）。
/// AND 掩码行必须按 4 字节对齐（`((w+31)/32)*4`），非 32 倍数尺寸若按 `w*h/8` 算会被系统读串行。
pub fn build_icon_dib(size: usize) -> Vec<u8> {
    let n = size.max(1);
    let pixels = render_rgba(n);
    let xor_bytes = n * n * 4;
    let and_stride = n.div_ceil(32) * 4;
    let and_bytes = and_stride * n;
    let header = 40usize;

    let mut dib = Vec::with_capacity(header + xor_bytes + and_bytes);
    dib.extend_from_slice(&(header as u32).to_le_bytes());
    dib.extend_from_slice(&(n as i32).to_le_bytes());
    // biHeight 是 XOR + AND 两张位图高度之和，写错会上下两半错位
    dib.extend_from_slice(&((n * 2) as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&(xor_bytes as u32).to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());

    for y in (0..n).rev() {
        for x in 0..n {
            let i = (y * n + x) * 4;
            dib.push(pixels[i + 2]);
            dib.push(pixels[i + 1]);
            dib.push(pixels[i]);
            dib.push(pixels[i + 3]);
        }
    }

    let mut mask = vec![0u8; and_bytes];
    for y in 0..n {
        for x in 0..n {
            let a = pixels[(y * n + x) * 4 + 3];
            if a < 128 {
                mask[y * and_stride + x / 8] |= 1 << (7 - (x % 8));
            }
        }
    }
    dib.extend_from_slice(&mask);
    dib
}

/// 打包多尺寸 `.ico` 文件映像（供 `rc.exe` 编译成 `RT_GROUP_ICON`/`RT_ICON`）。
pub fn build_ico(sizes: &[usize]) -> Vec<u8> {
    let dibs: Vec<Vec<u8>> = sizes.iter().map(|&s| build_icon_dib(s)).collect();
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());

    let mut offset = 6 + 16 * sizes.len();
    for (&s, dib) in sizes.iter().zip(&dibs) {
        let w = if s >= 256 { 0 } else { s.min(255) as u8 };
        out.push(w);
        out.push(w);
        out.push(0);
        out.push(0);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += dib.len();
    }
    for dib in &dibs {
        out.extend_from_slice(dib);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brand_geometry_draws_bubble_and_two_lines() {
        // size=220 时 px_scale=10，设计坐标可直接乘 10 取像素中心
        let size = 220;
        let px = render_rgba(size);
        let at = |ux: f32, uy: f32| {
            let x = (ux * 10.0) as usize;
            let y = (uy * 10.0) as usize;
            let i = (y * size + x) * 4;
            [px[i], px[i + 1], px[i + 2], px[i + 3]]
        };
        assert_eq!(at(0.2, 0.2)[3], 0, "圆角外必须透明");
        assert_eq!(at(11.0, 2.0), [11, 132, 74, 255], "方块顶部底色为品牌绿");
        assert_eq!(at(11.0, 10.5), [255, 255, 255, 255], "两横线之间是白底气泡");
        assert_eq!(at(11.0, 8.8), [11, 132, 74, 255], "第一条横线位置准确");
        assert_eq!(at(10.0, 12.2), [11, 132, 74, 255], "第二条横线位置准确");
        assert_eq!(at(13.5, 12.2), [255, 255, 255, 255], "第二条横线比第一条短");
    }

    #[test]
    fn ico_entries_offsets_and_aligned_and_mask_are_consistent() {
        let sizes = [16usize, 20, 24, 32, 48, 256];
        let ico = build_ico(&sizes);
        assert_eq!(u16::from_le_bytes([ico[0], ico[1]]), 0);
        assert_eq!(u16::from_le_bytes([ico[2], ico[3]]), 1);
        assert_eq!(u16::from_le_bytes([ico[4], ico[5]]) as usize, sizes.len());

        let mut expect_off = 6 + 16 * sizes.len();
        for (i, &s) in sizes.iter().enumerate() {
            let e = 6 + 16 * i;
            assert_eq!(ico[e], if s == 256 { 0 } else { s as u8 });
            let bytes_in_res =
                u32::from_le_bytes([ico[e + 8], ico[e + 9], ico[e + 10], ico[e + 11]]) as usize;
            let off =
                u32::from_le_bytes([ico[e + 12], ico[e + 13], ico[e + 14], ico[e + 15]]) as usize;
            assert_eq!(off, expect_off, "第 {i} 张图像偏移连续");
            let and_stride = s.div_ceil(32) * 4;
            assert_eq!(
                bytes_in_res,
                40 + s * s * 4 + and_stride * s,
                "bytesInRes 含 BITMAPINFOHEADER 且 AND 掩码按 4 字节对齐"
            );
            let bi_w = i32::from_le_bytes([ico[off + 4], ico[off + 5], ico[off + 6], ico[off + 7]]);
            let bi_h =
                i32::from_le_bytes([ico[off + 8], ico[off + 9], ico[off + 10], ico[off + 11]]);
            assert_eq!(bi_w, s as i32);
            assert_eq!(bi_h, (s * 2) as i32);
            expect_off += bytes_in_res;
        }
        assert_eq!(expect_off, ico.len());
    }

    #[test]
    fn render_sizes_all_have_transparent_corners_and_opaque_center() {
        for s in [16usize, 20, 24, 32, 48, 256] {
            let px = render_rgba(s);
            assert_eq!(px.len(), s * s * 4);
            assert_eq!(px[3], 0, "{s}px 左上角在圆角外必须 alpha=0");
            let c = ((s / 2) * s + s / 2) * 4;
            assert_eq!(px[c + 3], 255, "{s}px 中心必须不透明");
        }
    }

    #[test]
    fn icon_256_returns_same_cached_arc_with_full_rgba() {
        let a: std::sync::Arc<eframe::egui::IconData> = icon_256();
        let b: std::sync::Arc<eframe::egui::IconData> = icon_256();
        assert!(std::sync::Arc::ptr_eq(&a, &b));
        assert_eq!(a.rgba.len(), 256 * 256 * 4);
        assert_eq!(a.width, 256);
        assert_eq!(a.height, 256);
    }
}

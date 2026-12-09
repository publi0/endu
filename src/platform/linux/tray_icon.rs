//! Pure-Rust tray icon rasterizer (ARGB32 network byte order) and dbusmenu
//! helpers shared with macOS unit tests (`linux_pure`).
//!
//! Older GNOME 40 (`gnome-shell-extension-appindicator` on RHEL 9.9) often
//! cannot resolve user-installed SVGs from `~/.local/share/icons` without a
//! system icon cache rebuild; supplying inline `IconPixmap` bitmaps ensures
//! the tray icon renders crisply on GNOME 40+, KDE Plasma, XFCE, and Waybar.

use crate::status_item::IconPhase;

/// Escapes underscores for `com.canonical.dbusmenu` labels, where a single `_`
/// is interpreted as a keyboard mnemonic accelerator.
pub(crate) fn escape_dbusmenu_label(label: &str) -> String {
    label.replace('_', "__")
}

/// Brand colors from `resources/brand/endu-icon.svg`.
const INK_RGB: (f32, f32, f32) = (0x1b as f32, 0x2a as f32, 0x3a as f32);
const WAVE_RGB: (f32, f32, f32) = (0xc8 as f32, 0x40 as f32, 0x1e as f32);
const BADGE_RGB: (f32, f32, f32) = (0xc8 as f32, 0x40 as f32, 0x1e as f32);
/// Subtle light disc behind the glyph so the dark ink stays legible on dark
/// GNOME top panels (the default on RHEL 9.9 GNOME 40).
const DISC_RGB: (f32, f32, f32) = (0xf2 as f32, 0xed as f32, 0xe4 as f32);

/// Zigzag voice crossbar in the 24x24 design square.
const WAVE_POINTS: [(f32, f32); 8] = [
    (4.5, 12.0),
    (6.0, 12.0),
    (8.0, 8.5),
    (10.5, 15.5),
    (13.0, 9.0),
    (15.0, 13.5),
    (16.5, 12.0),
    (20.0, 12.0),
];

/// Renders Endu's tray icon at `size x size` in SNI `IconPixmap` format:
/// `(width, height, argb32_big_endian_bytes)`.
pub(crate) fn render_tray_pixmap(
    size: i32,
    phase: IconPhase,
    ready_to_paste: bool,
) -> (i32, i32, Vec<u8>) {
    let dim = size.max(1) as usize;
    let mut bytes = Vec::with_capacity(dim * dim * 4);
    let scale = 24.0 / dim as f32;
    let stroke_half = 1.15_f32;
    let show_badge = phase == IconPhase::Recording || ready_to_paste;
    let glyph_alpha = if phase == IconPhase::Processing {
        0.58_f32
    } else {
        1.0_f32
    };

    for y in 0..dim {
        for x in 0..dim {
            let mut acc_a = 0.0_f32;
            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;

            // 2x2 supersampling keeps edges crisp at 22px and 32px.
            for sy in 0..2 {
                for sx in 0..2 {
                    let px = (x as f32 + (sx as f32 + 0.5) * 0.5) * scale;
                    let py = (y as f32 + (sy as f32 + 0.5) * 0.5) * scale;
                    let (a, r, g, b) =
                        sample_design_point(px, py, stroke_half, glyph_alpha, show_badge);
                    acc_a += a;
                    acc_r += r * a;
                    acc_g += g * a;
                    acc_b += b * a;
                }
            }

            let out_a = (acc_a * 0.25).clamp(0.0, 1.0);
            let (out_r, out_g, out_b) = if acc_a > 1e-4 {
                (
                    (acc_r / acc_a).clamp(0.0, 255.0),
                    (acc_g / acc_a).clamp(0.0, 255.0),
                    (acc_b / acc_a).clamp(0.0, 255.0),
                )
            } else {
                (0.0, 0.0, 0.0)
            };

            bytes.push((out_a * 255.0).round() as u8);
            bytes.push(out_r.round() as u8);
            bytes.push(out_g.round() as u8);
            bytes.push(out_b.round() as u8);
        }
    }

    (dim as i32, dim as i32, bytes)
}

fn sample_design_point(
    px: f32,
    py: f32,
    stroke_half: f32,
    glyph_alpha: f32,
    show_badge: bool,
) -> (f32, f32, f32, f32) {
    // 1. Optional recording / ready-to-paste indicator dot at top right.
    if show_badge {
        let bx = px - 19.8;
        let by = py - 4.2;
        let bd = (bx * bx + by * by).sqrt();
        if bd <= 3.0 {
            return (1.0, BADGE_RGB.0, BADGE_RGB.1, BADGE_RGB.2);
        }
    }

    // 2. Soft circular badge background so the glyph is legible on dark panels.
    let dx = px - 12.0;
    let dy = py - 12.0;
    let dist_center = (dx * dx + dy * dy).sqrt();
    if dist_center > 11.4 {
        return (0.0, 0.0, 0.0, 0.0);
    }

    // 3. Zigzag voice crossbar in terracotta.
    let mut wave_dist = f32::MAX;
    for pair in WAVE_POINTS.windows(2) {
        wave_dist = wave_dist.min(dist_to_segment(px, py, pair[0], pair[1]));
    }
    if wave_dist <= stroke_half {
        return blend_over_disc(WAVE_RGB, glyph_alpha);
    }

    // 4. Open "e" arc (radius 7.6, leaving a 45-degree opening at lower right).
    let angle = dy.atan2(dx).to_degrees();
    // Opening spans (0 deg, 45 deg) below the horizontal right crossbar.
    let in_opening = angle > 2.0 && angle < 45.0;
    let ring_dist = (dist_center - 7.6).abs();
    if !in_opening && ring_dist <= stroke_half {
        return blend_over_disc(INK_RGB, glyph_alpha);
    }

    (0.95, DISC_RGB.0, DISC_RGB.1, DISC_RGB.2)
}

fn blend_over_disc(fg: (f32, f32, f32), alpha: f32) -> (f32, f32, f32, f32) {
    let inv = 1.0 - alpha;
    (
        1.0,
        fg.0 * alpha + DISC_RGB.0 * inv,
        fg.1 * alpha + DISC_RGB.1 * inv,
        fg.2 * alpha + DISC_RGB.2 * inv,
    )
}

fn dist_to_segment(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let vx = b.0 - a.0;
    let vy = b.1 - a.1;
    let len_sq = vx * vx + vy * vy;
    if len_sq <= 1e-6 {
        return ((px - a.0).powi(2) + (py - a.1).powi(2)).sqrt();
    }
    let t = (((px - a.0) * vx + (py - a.1) * vy) / len_sq).clamp(0.0, 1.0);
    let proj_x = a.0 + t * vx;
    let proj_y = a.1 + t * vy;
    ((px - proj_x).powi(2) + (py - proj_y).powi(2)).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_dbusmenu_underscores() {
        assert_eq!(escape_dbusmenu_label("hello_world"), "hello__world");
        assert_eq!(escape_dbusmenu_label("a__b_c"), "a____b__c");
        assert_eq!(escape_dbusmenu_label("Open Settings"), "Open Settings");
    }

    #[test]
    fn renders_valid_argb32_tray_pixmaps_per_phase() {
        let (w, h, idle) = render_tray_pixmap(24, IconPhase::Idle, false);
        assert_eq!((w, h), (24, 24));
        assert_eq!(idle.len(), 24 * 24 * 4);
        // Top-left corner outside the circular badge is fully transparent.
        assert_eq!(idle[0], 0);
        // Center pixel is opaque.
        let center = (12 * 24 + 12) * 4;
        assert!(idle[center] > 200);

        let (_, _, recording) = render_tray_pixmap(24, IconPhase::Recording, false);
        let (_, _, processing) = render_tray_pixmap(24, IconPhase::Processing, false);
        assert_ne!(idle, recording);
        assert_ne!(idle, processing);
    }
}

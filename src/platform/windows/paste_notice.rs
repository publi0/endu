//! A brief, click-through notice for a result kept after the destination
//! changed, beside the HUD's edge, as on macOS.

use std::time::{Duration, Instant};

use super::hud_screen;
use super::overlay::{Overlay, TextLayout, composite_mask, text_mask};
use crate::i18n::t;

const WIDTH: f32 = 340.0;
const HEIGHT: f32 = 76.0;
const RADIUS: f32 = 10.0;
const SHOWN_FOR: Duration = Duration::from_secs(5);

fn notice_copy(copied_to_clipboard: bool, paste_last: Option<&str>) -> (&'static str, String) {
    if copied_to_clipboard {
        (
            t("Dictation copied"),
            t("Auto-paste did not complete. Press Ctrl+V\nto paste the text in the app you choose.")
                .into(),
        )
    } else if let Some(shortcut) = paste_last {
        (
            t("Dictation ready"),
            tf!(
                "Auto-paste paused. Press {shortcut} to insert\nthe text in the app you choose.",
                shortcut = shortcut
            ),
        )
    } else {
        (
            t("Dictation ready"),
            t("Auto-paste paused. Use Paste Last Dictation in the\ntray menu to insert the text in the app you choose.")
                .into(),
        )
    }
}

fn paste_last_shortcut() -> Option<String> {
    crate::app_settings::paste_last_binding()
        .filter(|binding| !binding.is_empty())
        .map(|binding| binding.keycaps().join("+"))
}

pub struct PasteNotice {
    overlay: Overlay,
    until: Option<Instant>,
    copy: (&'static str, String),
}

impl PasteNotice {
    pub fn new() -> Result<Self, &'static str> {
        let overlay =
            Overlay::new("Endu — dictation ready").map_err(|_| "could not create the notice")?;
        Ok(Self {
            overlay,
            until: None,
            copy: notice_copy(false, None),
        })
    }

    pub fn show(&mut self, copied_to_clipboard: bool) {
        self.copy = notice_copy(copied_to_clipboard, paste_last_shortcut().as_deref());
        self.until = Some(Instant::now() + SHOWN_FOR);
        self.draw();
    }

    fn draw(&mut self) {
        let preferences = crate::hud_settings::current();
        let Some(screen) = hud_screen::resolve(preferences) else {
            return;
        };
        let scale = screen.scale;
        let width = (WIDTH * scale).round() as usize;
        let height = (HEIGHT * scale).round() as usize;
        // Leave 16 points between the visible HUD and the notice.
        let gap = f32::from(preferences.edge_distance) + 16.0 * preferences.size.scale() + 16.0;
        let work = screen.work_area;
        let left = work.left + (work.right - work.left - width as i32) / 2;
        let top = hud_screen::window_top(
            preferences.position,
            work,
            height as i32,
            height as i32,
            (gap * scale).round() as i32,
        );
        let title = text_mask(
            self.copy.0,
            (13.0 * scale).round() as i32,
            700,
            TextLayout::Line,
            width,
            (20.0 * scale).round() as usize,
        );
        let detail = text_mask(
            &self.copy.1,
            (11.0 * scale).round() as i32,
            400,
            TextLayout::Wrapped,
            (width as f32 - 24.0 * scale).round() as usize,
            (32.0 * scale).round() as usize,
        );
        let Some(pixels) = self.overlay.frame(width, height) else {
            return;
        };
        paint_panel(pixels, width, height, RADIUS * scale);
        composite_mask(
            pixels,
            width,
            &title,
            width,
            (0, (10.0 * scale).round() as usize),
            [1.0, 1.0, 1.0],
            1.0,
        );
        composite_mask(
            pixels,
            width,
            &detail,
            (width as f32 - 24.0 * scale).round() as usize,
            (
                (12.0 * scale).round() as usize,
                (34.0 * scale).round() as usize,
            ),
            [0.78, 0.80, 0.83],
            1.0,
        );
        self.overlay.present(left, top);
    }

    pub fn hide(&mut self) {
        self.until = None;
        self.overlay.hide();
    }

    pub fn is_at_rest(&self) -> bool {
        self.until.is_none()
    }

    pub fn maintain(&mut self) {
        if self.until.is_some_and(|until| Instant::now() >= until) {
            self.hide();
        }
    }
}

/// The dark rounded panel, premultiplied, with antialiased corners.
fn paint_panel(pixels: &mut [u8], width: usize, height: usize, radius: f32) {
    let color = [0.12_f32, 0.13, 0.15];
    let opacity = 0.97_f32;
    let (half_w, half_h) = (width as f32 / 2.0, height as f32 / 2.0);
    for row in 0..height {
        for column in 0..width {
            let x = (column as f32 + 0.5 - half_w).abs() - (half_w - radius);
            let y = (row as f32 + 0.5 - half_h).abs() - (half_h - radius);
            let outside = x.max(0.0).hypot(y.max(0.0)) + x.max(y).min(0.0) - radius;
            let alpha = (0.5 - outside).clamp(0.0, 1.0) * opacity;
            let offset = (row * width + column) * 4;
            pixels[offset] = (color[2] * alpha * 255.0).round() as u8;
            pixels[offset + 1] = (color[1] * alpha * 255.0).round() as u8;
            pixels[offset + 2] = (color[0] * alpha * 255.0).round() as u8;
            pixels[offset + 3] = (alpha * 255.0).round() as u8;
        }
    }
}

//! The dictation HUD on Windows: the shared `HudModel` painted on the CPU
//! (`hud_paint`, the macOS shader's math) into a click-through overlay on
//! the selected monitor. The UI loop drives it at frame rate while it is
//! not at rest.
//!
//! While transcribing, hovering the capsule reveals the stop button, as on
//! macOS; the overlay takes clicks only while the pointer is over it.

use std::sync::Arc;
use std::time::Instant;

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

use super::hud_paint;
use super::hud_screen;
use super::overlay::{Overlay, TextLayout, composite_mask, text_mask};
use crate::dictation_indicator::DictationIndicatorEvent;
use crate::hud_model::{
    CAPSULE_HEIGHT, HudModel, HudNotice, WINDOW_HEIGHT, WINDOW_WIDTH, hit_test_processing_pill,
};

type OnCancel = Arc<dyn Fn() + Send + Sync>;

pub struct DictationIndicatorUi {
    hud: Option<Hud>,
    on_cancel: OnCancel,
}

struct Hud {
    overlay: Overlay,
    model: HudModel,
    /// Stops the newest transcription and keeps its audio.
    on_cancel: OnCancel,
    /// The pointer is over the capsule while it can be stopped.
    hovered: bool,
    /// Steps and paints frames until the model settles.
    active: bool,
    /// The notice's mask and what it was drawn for.
    notice: Option<(NoticeKey, Vec<u8>)>,
    position: (i32, i32),
    size: (usize, usize),
    /// When the overlay was last placed; monitors are not re-read every frame.
    placed_at: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq)]
struct NoticeKey {
    code: u32,
    language: crate::i18n::Language,
    width: usize,
    height: usize,
    pixel_height: i32,
}

impl DictationIndicatorUi {
    pub fn new(on_cancel_processing: OnCancel) -> Self {
        let hud = Hud::new(on_cancel_processing.clone())
            .inspect_err(|error| tracing::error!(%error, "could not create the dictation HUD"))
            .ok();
        Self {
            hud,
            on_cancel: on_cancel_processing,
        }
    }

    pub fn handle(&mut self, event: DictationIndicatorEvent, _cx: &mut gpui::App) {
        if self.hud.is_none()
            && matches!(
                event,
                DictationIndicatorEvent::Preparing | DictationIndicatorEvent::Started
            )
        {
            self.hud = Hud::new(self.on_cancel.clone())
                .inspect_err(|error| tracing::error!(%error, "could not create the dictation HUD"))
                .ok();
        }
        if let Some(hud) = &mut self.hud {
            hud.handle(event);
        }
    }

    pub fn follow_pointer(&mut self, _cx: &mut gpui::App) {
        if let Some(hud) = &mut self.hud {
            hud.maintain();
        }
    }

    pub fn is_at_rest(&self) -> bool {
        self.hud
            .as_ref()
            .is_none_or(|hud| !hud.active && !hud.overlay.is_shown())
    }
}

impl Hud {
    fn new(on_cancel: OnCancel) -> color_eyre::Result<Self> {
        Ok(Self {
            overlay: Overlay::new("Endu dictation")?,
            model: HudModel::new(),
            on_cancel,
            hovered: false,
            active: false,
            notice: None,
            position: (0, 0),
            size: (0, 0),
            placed_at: None,
        })
    }

    fn handle(&mut self, event: DictationIndicatorEvent) {
        if matches!(
            event,
            DictationIndicatorEvent::Preparing | DictationIndicatorEvent::Started
        ) {
            self.place();
        }
        self.model.handle(event);
        self.model.state_generation = self.model.state_generation.wrapping_add(1);
        if self.model.should_be_active() {
            self.active = true;
        }
    }

    /// Sizes and positions the overlay on the selected monitor.
    fn place(&mut self) {
        let preferences = crate::hud_settings::current();
        let Some(screen) = hud_screen::resolve(preferences) else {
            return;
        };
        let size_factor = preferences.size.scale();
        self.model.set_viewport(screen.scale, size_factor);
        let pixels = screen.scale * size_factor;
        let width = (WINDOW_WIDTH * pixels).round() as i32;
        let height = (WINDOW_HEIGHT * pixels).round() as i32;
        let work = screen.work_area;
        let left = work.left + (work.right - work.left - width) / 2;
        let top = hud_screen::window_top(
            preferences.position,
            work,
            height,
            (CAPSULE_HEIGHT * pixels).round() as i32,
            (f32::from(preferences.edge_distance) * screen.scale).round() as i32,
        );
        self.position = (left, top);
        self.size = (width.max(1) as usize, height.max(1) as usize);
        self.placed_at = Some(Instant::now());
    }

    fn maintain(&mut self) {
        if !self.active {
            self.overlay.hide();
            return;
        }
        self.update_hover();
        // Follow the pointer, the active window or a settings change twice a
        // second rather than on every frame; never move under the pointer.
        if !self.hovered
            && self
                .placed_at
                .is_none_or(|at| at.elapsed() >= std::time::Duration::from_millis(500))
        {
            self.place();
        }
        let (frame, keep_rendering) = self.model.step_frame(Instant::now());
        if !keep_rendering && !self.model.should_be_active() {
            self.active = false;
            self.clear_hover();
            self.overlay.hide();
            return;
        }
        let (width, height) = self.size;
        let notice = self.prepare_notice_mask(width, height);
        let Some(pixels) = self.overlay.frame(width, height) else {
            return;
        };
        hud_paint::paint(&frame, width, height, pixels);
        if let Some((ink, alpha)) = notice
            && let Some((_, mask)) = &self.notice
        {
            composite_mask(pixels, width, mask, width, (0, 0), ink, alpha);
        }
        self.overlay.present(self.position.0, self.position.1);
    }

    /// Reveals the stop button under the pointer while a transcription can
    /// be stopped, and stops it on a click released over the button.
    fn update_hover(&mut self) {
        let mut pointer = POINT::default();
        // SAFETY: Writes the cursor position.
        let located = unsafe { GetCursorPos(&mut pointer) }.is_ok();
        if !located || !self.model.can_cancel_processing() || !self.overlay.is_shown() {
            self.clear_hover();
            return;
        }
        let pixels = (self.model.scale * self.model.size_factor).max(0.01);
        if let Some(release_point) = self.overlay.take_release() {
            let (rx, ry) = capsule_point(release_point, self.position, self.size, pixels);
            let (_, released_over_cancel) = hit_test_processing_pill(rx, ry, self.hovered);
            if released_over_cancel {
                self.clear_hover();
                tracing::info!("HUD stop button pressed");
                (self.on_cancel)();
                return;
            }
        }
        let (x, y) = capsule_point(pointer, self.position, self.size, pixels);
        let (hovered, over_cancel) = hit_test_processing_pill(x, y, self.hovered);
        let pressed = self.overlay.is_pressed();
        self.hovered = hovered || pressed;
        self.model
            .set_hover_state(self.hovered, over_cancel, pressed && over_cancel);
        self.overlay.set_accepts_clicks(over_cancel || pressed);
    }

    fn clear_hover(&mut self) {
        if self.hovered {
            self.hovered = false;
            self.model.set_hover_state(false, false, false);
        }
        self.overlay.set_accepts_clicks(false);
    }

    /// Prepares the cached written notice ("No audio") mask over the capsule,
    /// returning its ink and opacity when visible.
    fn prepare_notice_mask(&mut self, width: usize, height: usize) -> Option<([f32; 3], f32)> {
        let (code, alpha) = self.model.notice_state(Instant::now());
        if code == 0 || alpha <= 0.0 {
            return None;
        }
        let preferences = crate::hud_settings::current();
        let dark = preferences.appearance.is_dark(self.model.system_dark);
        let ink = if dark {
            [0.86, 0.86, 0.86]
        } else {
            // Jenipapo on the Tabatinga capsule, as on macOS.
            [0.106, 0.165, 0.227]
        };
        let key = NoticeKey {
            code,
            language: crate::i18n::language(),
            width,
            height,
            pixel_height: (7.5 * self.model.size_factor * self.model.scale).round() as i32,
        };
        if self
            .notice
            .as_ref()
            .is_none_or(|(cached, _)| *cached != key)
        {
            let text = if code == HudNotice::NoAudio.code() {
                crate::i18n::t("No audio")
            } else {
                crate::i18n::t("Low audio")
            };
            let mask = text_mask(
                text,
                key.pixel_height.max(6),
                600,
                TextLayout::Line,
                width,
                height,
            );
            self.notice = Some((key, mask));
        }
        Some((ink, alpha))
    }
}

/// A screen pixel in the shader's centered capsule coordinates (`+x` right,
/// `+y` down), for an overlay at `position` of `size` drawn at `pixels`
/// physical pixels per point.
fn capsule_point(
    pointer: POINT,
    position: (i32, i32),
    size: (usize, usize),
    pixels: f32,
) -> (f32, f32) {
    let center_x = position.0 as f32 + size.0 as f32 / 2.0;
    let center_y = position.1 as f32 + size.1 as f32 / 2.0;
    (
        (pointer.x as f32 + 0.5 - center_x) / pixels,
        (pointer.y as f32 + 0.5 - center_y) / pixels,
    )
}

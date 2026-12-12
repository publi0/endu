//! The floating dictation HUD pill on Linux (GNOME 40 Wayland via XWayland,
//! GNOME on Xorg, KDE, XFCE, and other X11/XWayland desktops).
//!
//! Draws the shared `HudModel` on the CPU (`hud_paint`, the exact macOS Metal
//! shader math) into a 32-bit ARGB `override_redirect` X11 overlay window with
//! an empty XShape input region:
//! - Never activates Endu or steals keyboard focus.
//! - 100% click-through.
//! - Positioned cleanly on the selected monitor (respecting Top/Bottom,
//!   edge distance, size, color palettes, brightness, and GNOME's top bar).
//! - Unmapped with zero idle CPU when at rest.

use std::sync::Arc;
use std::time::{Duration, Instant};

use color_eyre::eyre::{Result, bail, eyre};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClipOrdering, Colormap, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _,
    CreateGCAux, CreateWindowAux, Gcontext, ImageFormat, PropMode, StackMode, VisualClass, Window,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::hud_paint;
use crate::dictation_indicator::DictationIndicatorEvent;
use crate::hud_model::{CAPSULE_HEIGHT, HudModel, HudNotice, WINDOW_HEIGHT, WINDOW_WIDTH};
use crate::hud_settings::{HudPreferences, HudScreen, MonitorId};

type OnCancel = Arc<dyn Fn() + Send + Sync>;

/// Fallback top-bar clearance on GNOME when `_NET_WORKAREA` does not report
/// a top strut (e.g. XWayland sessions where Mutter exposes full output rect).
const GNOME_TOP_BAR_FALLBACK_PX: i32 = 32;
const PLACEMENT_REFRESH_INTERVAL: Duration = Duration::from_millis(500);

pub struct DictationIndicatorUi {
    hud: Option<Hud>,
    _on_cancel: OnCancel,
}

impl DictationIndicatorUi {
    pub fn new(on_cancel_processing: OnCancel) -> Self {
        let hud = Hud::new()
            .inspect_err(
                |error| tracing::debug!(%error, "Linux floating dictation HUD unavailable"),
            )
            .ok();
        Self {
            hud,
            _on_cancel: on_cancel_processing,
        }
    }

    pub fn handle(&mut self, event: DictationIndicatorEvent, _cx: &mut gpui::App) {
        let should_init = self.hud.as_ref().is_none_or(|hud| hud.overlay.is_broken());
        if should_init
            && matches!(
                event,
                DictationIndicatorEvent::Preparing | DictationIndicatorEvent::Started
            )
        {
            self.hud = Hud::new()
                .inspect_err(
                    |error| tracing::debug!(%error, "Linux floating dictation HUD unavailable"),
                )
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

struct Hud {
    overlay: X11HudOverlay,
    model: HudModel,
    active: bool,
    position: (i32, i32),
    size: (usize, usize),
    pixels: Vec<u8>,
    placed_at: Option<Instant>,
}

impl Hud {
    fn new() -> Result<Self> {
        Ok(Self {
            overlay: X11HudOverlay::new()?,
            model: HudModel::new(),
            active: false,
            position: (0, 0),
            size: (WINDOW_WIDTH as usize, WINDOW_HEIGHT as usize),
            pixels: Vec::new(),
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

    fn place(&mut self) {
        let preferences = crate::hud_settings::current();
        let screen = self.overlay.resolve_screen(preferences);
        let size_factor = preferences.size.scale();
        self.model.set_viewport(screen.scale, size_factor);
        let px_per_pt = screen.scale * size_factor;
        let width = (WINDOW_WIDTH * px_per_pt).round().max(1.0) as i32;
        let height = (WINDOW_HEIGHT * px_per_pt).round().max(1.0) as i32;
        let capsule_height = (CAPSULE_HEIGHT * px_per_pt).round().max(1.0) as i32;
        let gap = (f32::from(preferences.edge_distance) * screen.scale).round() as i32;

        let left = screen.work.left + (screen.work.right - screen.work.left - width) / 2;
        let top = hud_paint::window_top(
            preferences.position,
            screen.work.top,
            screen.work.bottom,
            height,
            capsule_height,
            gap,
        );
        self.position = (left, top);
        self.size = (width as usize, height as usize);
        self.placed_at = Some(Instant::now());
    }

    fn maintain(&mut self) {
        if !self.active {
            self.overlay.hide();
            return;
        }
        if self
            .placed_at
            .is_none_or(|at| at.elapsed() >= PLACEMENT_REFRESH_INTERVAL)
        {
            self.place();
        }
        let now = Instant::now();
        let (frame, keep_rendering) = self.model.step_frame(now);
        if !keep_rendering && !self.model.should_be_active() {
            self.active = false;
            self.overlay.hide();
            return;
        }
        let (width, height) = self.size;
        let byte_len = width.saturating_mul(height).saturating_mul(4);
        if byte_len == 0 {
            return;
        }
        if self.pixels.len() != byte_len {
            self.pixels.resize(byte_len, 0);
        }
        hud_paint::paint(&frame, width, height, &mut self.pixels);

        let (notice_code, notice_alpha) = self.model.notice_state(now);
        if notice_code != 0 && notice_alpha > 0.0 {
            let preferences = crate::hud_settings::current();
            let dark = preferences.appearance.is_dark(self.model.system_dark);
            let ink = if dark {
                [0.86, 0.86, 0.86]
            } else {
                [0.106, 0.165, 0.227]
            };
            let label = if notice_code == HudNotice::NoAudio.code() {
                crate::i18n::t("No audio")
            } else {
                crate::i18n::t("Low audio")
            };
            hud_paint::composite_notice_label(
                &mut self.pixels,
                width,
                height,
                label,
                ink,
                notice_alpha,
                self.model.scale * self.model.size_factor,
            );
        }

        self.overlay.present(
            self.position.0,
            self.position.1,
            width,
            height,
            &self.pixels,
        );
    }
}

#[derive(Clone, Copy)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Rect {
    fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    fn intersect(self, other: Self) -> Option<Self> {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right);
        let bottom = self.bottom.min(other.bottom);
        (right > left && bottom > top).then_some(Self {
            left,
            top,
            right,
            bottom,
        })
    }
}

struct ResolvedScreen {
    work: Rect,
    scale: f32,
}

struct MonitorInfo {
    id: MonitorId,
    rect: Rect,
    primary: bool,
}

struct X11HudOverlay {
    conn: RustConnection,
    root: Window,
    window: Window,
    colormap: Colormap,
    gc: Gcontext,
    screen_width: i32,
    screen_height: i32,
    scale: f32,
    net_workarea: Option<Atom>,
    net_active_window: Option<Atom>,
    shown: bool,
    broken: bool,
    last_geom: Option<(i32, i32, usize, usize)>,
}

impl X11HudOverlay {
    fn new() -> Result<Self> {
        if !super::x11::has_display() {
            bail!("DISPLAY is not set");
        }
        let (conn, screen_num) =
            RustConnection::connect(None).map_err(|err| eyre!("X11 connect failed: {err}"))?;
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| eyre!("no X11 screen"))?;
        let root = screen.root;
        let screen_width = i32::from(screen.width_in_pixels);
        let screen_height = i32::from(screen.height_in_pixels);

        let visual_id = find_argb32_visual(screen)
            .ok_or_else(|| eyre!("no 32-bit ARGB TrueColor visual available"))?;

        let colormap = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual_id)?
            .check()?;

        let window = conn.generate_id()?;
        let win_aux = CreateWindowAux::new()
            .background_pixel(0)
            .border_pixel(0)
            .colormap(colormap)
            .override_redirect(1);
        conn.create_window(
            32,
            window,
            root,
            0,
            0,
            WINDOW_WIDTH as u16,
            WINDOW_HEIGHT as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            visual_id,
            &win_aux,
        )?
        .check()?;

        let gc = conn.generate_id()?;
        conn.create_gc(gc, window, &CreateGCAux::new())?.check()?;

        // Configure non-focusing floating notification properties and empty
        // input shape so the HUD is strictly observational and click-through.
        configure_overlay_properties(&conn, window);
        let _ = conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            ClipOrdering::UNSORTED,
            window,
            0,
            0,
            &[],
        );
        let _ = conn.flush();

        let scale = detect_x11_scale(&conn, root);
        let net_workarea = intern_atom(&conn, b"_NET_WORKAREA");
        let net_active_window = intern_atom(&conn, b"_NET_ACTIVE_WINDOW");

        Ok(Self {
            conn,
            root,
            window,
            colormap,
            gc,
            screen_width,
            screen_height,
            scale,
            net_workarea,
            net_active_window,
            shown: false,
            broken: false,
            last_geom: None,
        })
    }

    fn is_shown(&self) -> bool {
        self.shown
    }

    fn is_broken(&self) -> bool {
        self.broken
    }

    fn hide(&mut self) {
        if !self.shown {
            return;
        }
        let _ = self.conn.unmap_window(self.window);
        let _ = self.conn.flush();
        self.shown = false;
    }

    fn present(&mut self, x: i32, y: i32, width: usize, height: usize, pixels: &[u8]) {
        if self.broken || width == 0 || height == 0 {
            return;
        }
        let Ok(w16) = u16::try_from(width) else {
            return;
        };
        let Ok(h16) = u16::try_from(height) else {
            return;
        };
        let geom = (x, y, width, height);
        if self.last_geom != Some(geom) || !self.shown {
            let aux = ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .width(width as u32)
                .height(height as u32)
                .stack_mode(StackMode::ABOVE);
            if self.conn.configure_window(self.window, &aux).is_err() {
                self.broken = true;
                self.shown = false;
                return;
            }
            self.last_geom = Some(geom);
        }
        if !self.shown {
            if self.conn.map_window(self.window).is_err() {
                self.broken = true;
                return;
            }
            let raise = ConfigureWindowAux::new().stack_mode(StackMode::ABOVE);
            let _ = self.conn.configure_window(self.window, &raise);
            self.shown = true;
        }

        // Upload in horizontal strips bounded by the X server's max request
        // length so large HiDPI HUD frames never fail with BadLength.
        let row_bytes = width * 4;
        let max_bytes = self
            .conn
            .maximum_request_bytes()
            .saturating_sub(256)
            .max(row_bytes);
        let max_rows = (max_bytes / row_bytes).clamp(1, height);
        let mut row = 0;
        while row < height {
            let rows = (height - row).min(max_rows);
            let start = row * row_bytes;
            let end = start + rows * row_bytes;
            let Ok(dst_y) = i16::try_from(row) else {
                break;
            };
            let Ok(strip_h) = u16::try_from(rows) else {
                break;
            };
            if self
                .conn
                .put_image(
                    ImageFormat::Z_PIXMAP,
                    self.window,
                    self.gc,
                    w16,
                    strip_h,
                    0,
                    dst_y,
                    0,
                    32,
                    &pixels[start..end],
                )
                .is_err()
            {
                self.broken = true;
                self.shown = false;
                return;
            }
            row += rows;
        }
        let _ = h16;
        if self.conn.flush().is_err() {
            self.broken = true;
            self.shown = false;
            return;
        }
        while let Ok(Some(_)) = self.conn.poll_for_event() {}
    }

    fn resolve_screen(&self, preferences: HudPreferences) -> ResolvedScreen {
        let monitors = self.query_monitors();
        let fallback_rect = Rect {
            left: 0,
            top: 0,
            right: self.screen_width.max(1),
            bottom: self.screen_height.max(1),
        };
        let chosen = self
            .select_monitor(&monitors, preferences)
            .unwrap_or(fallback_rect);
        let mut work = self
            .query_workarea()
            .and_then(|wa| chosen.intersect(wa))
            .unwrap_or(chosen);

        // On GNOME 40 Wayland (XWayland), `_NET_WORKAREA` often spans the full
        // output without subtracting the 28-32px GNOME Shell top bar. Reserve
        // top-bar clearance on the top-edge monitor so `HudPosition::Top` never
        // sits behind the GNOME panel.
        if super::util::is_gnome() && work.top == chosen.top && chosen.top == 0 {
            let inset = (GNOME_TOP_BAR_FALLBACK_PX as f32 * self.scale).round() as i32;
            if work.bottom - work.top > inset + 64 {
                work.top += inset;
            }
        }

        ResolvedScreen {
            work,
            scale: self.scale,
        }
    }

    fn select_monitor(
        &self,
        monitors: &[MonitorInfo],
        preferences: HudPreferences,
    ) -> Option<Rect> {
        if monitors.is_empty() {
            return None;
        }
        match preferences.screen {
            HudScreen::FixedMonitor => {
                if let Some(target_id) = preferences.fixed_monitor
                    && let Some(found) = monitors.iter().find(|m| m.id == target_id)
                {
                    return Some(found.rect);
                }
            }
            HudScreen::Pointer => {
                if let Ok(cookie) = self.conn.query_pointer(self.root)
                    && let Ok(reply) = cookie.reply()
                {
                    let (px, py) = (i32::from(reply.root_x), i32::from(reply.root_y));
                    if let Some(found) = monitors.iter().find(|m| m.rect.contains(px, py)) {
                        return Some(found.rect);
                    }
                }
            }
            HudScreen::ActiveWindow => {
                if let Some((cx, cy)) = self.active_window_center()
                    && let Some(found) = monitors.iter().find(|m| m.rect.contains(cx, cy))
                {
                    return Some(found.rect);
                }
            }
        }
        monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| monitors.first())
            .map(|m| m.rect)
    }

    fn query_monitors(&self) -> Vec<MonitorInfo> {
        let Ok(res_cookie) = self.conn.randr_get_screen_resources_current(self.root) else {
            return Vec::new();
        };
        let Ok(res) = res_cookie.reply() else {
            return Vec::new();
        };
        let primary_output = self
            .conn
            .randr_get_output_primary(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.output)
            .unwrap_or(0);

        let mut monitors = Vec::new();
        for output in res.outputs {
            let Ok(out_cookie) = self
                .conn
                .randr_get_output_info(output, res.config_timestamp)
            else {
                continue;
            };
            let Ok(out_info) = out_cookie.reply() else {
                continue;
            };
            if out_info.crtc == 0 {
                continue;
            }
            let Ok(crtc_cookie) = self
                .conn
                .randr_get_crtc_info(out_info.crtc, res.config_timestamp)
            else {
                continue;
            };
            let Ok(crtc) = crtc_cookie.reply() else {
                continue;
            };
            if crtc.width == 0 || crtc.height == 0 {
                continue;
            }
            let name = String::from_utf8_lossy(&out_info.name);
            let rect = Rect {
                left: i32::from(crtc.x),
                top: i32::from(crtc.y),
                right: i32::from(crtc.x) + i32::from(crtc.width),
                bottom: i32::from(crtc.y) + i32::from(crtc.height),
            };
            monitors.push(MonitorInfo {
                id: super::parsers::monitor_id_for_output(&name),
                rect,
                primary: output == primary_output,
            });
        }
        monitors
    }

    fn query_workarea(&self) -> Option<Rect> {
        let atom = self.net_workarea?;
        let reply = self
            .conn
            .get_property(false, self.root, atom, AtomEnum::CARDINAL, 0, 4)
            .ok()?
            .reply()
            .ok()?;
        let mut values = reply.value32()?;
        let x = values.next()? as i32;
        let y = values.next()? as i32;
        let w = values.next()? as i32;
        let h = values.next()? as i32;
        (w > 0 && h > 0).then_some(Rect {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        })
    }

    fn active_window_center(&self) -> Option<(i32, i32)> {
        let atom = self.net_active_window?;
        let reply = self
            .conn
            .get_property(false, self.root, atom, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let win = reply.value32()?.next()?;
        if win == 0 {
            return None;
        }
        let geom = self.conn.get_geometry(win).ok()?.reply().ok()?;
        let translated = self
            .conn
            .translate_coordinates(win, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        Some((
            i32::from(translated.dst_x) + i32::from(geom.width) / 2,
            i32::from(translated.dst_y) + i32::from(geom.height) / 2,
        ))
    }
}

impl Drop for X11HudOverlay {
    fn drop(&mut self) {
        if self.shown {
            let _ = self.conn.unmap_window(self.window);
        }
        let _ = self.conn.destroy_window(self.window);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.free_colormap(self.colormap);
        let _ = self.conn.flush();
    }
}

fn find_argb32_visual(screen: &x11rb::protocol::xproto::Screen) -> Option<u32> {
    screen
        .allowed_depths
        .iter()
        .filter(|depth| depth.depth == 32)
        .flat_map(|depth| depth.visuals.iter())
        .find(|visual| {
            visual.class == VisualClass::TRUE_COLOR
                && visual.red_mask == 0x00ff_0000
                && visual.green_mask == 0x0000_ff00
                && visual.blue_mask == 0x0000_00ff
        })
        .map(|visual| visual.visual_id)
}

fn intern_atom(conn: &RustConnection, name: &[u8]) -> Option<Atom> {
    conn.intern_atom(false, name)
        .ok()?
        .reply()
        .ok()
        .map(|r| r.atom)
        .filter(|&atom| atom != 0)
}

fn configure_overlay_properties(conn: &RustConnection, window: Window) {
    if let (Some(net_wm_name), Some(utf8)) = (
        intern_atom(conn, b"_NET_WM_NAME"),
        intern_atom(conn, b"UTF8_STRING"),
    ) {
        let _ = conn.change_property8(
            PropMode::REPLACE,
            window,
            net_wm_name,
            utf8,
            b"Endu dictation",
        );
    }
    let _ = conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        b"endu\0endu\0",
    );
    if let (Some(wm_type), Some(notification)) = (
        intern_atom(conn, b"_NET_WM_WINDOW_TYPE"),
        intern_atom(conn, b"_NET_WM_WINDOW_TYPE_NOTIFICATION"),
    ) {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            window,
            wm_type,
            AtomEnum::ATOM,
            &[notification],
        );
    }
    if let Some(wm_state) = intern_atom(conn, b"_NET_WM_STATE") {
        let states: Vec<u32> = [
            b"_NET_WM_STATE_ABOVE".as_slice(),
            b"_NET_WM_STATE_STICKY".as_slice(),
            b"_NET_WM_STATE_SKIP_TASKBAR".as_slice(),
            b"_NET_WM_STATE_SKIP_PAGER".as_slice(),
        ]
        .into_iter()
        .filter_map(|name| intern_atom(conn, name))
        .collect();
        if !states.is_empty() {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                window,
                wm_state,
                AtomEnum::ATOM,
                &states,
            );
        }
    }
    // ICCCM WM_HINTS: InputHint (bit 0) = 1, input = 0 (never take focus).
    let wm_hints: [u32; 9] = [1, 0, 0, 0, 0, 0, 0, 0, 0];
    let _ = conn.change_property32(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_HINTS,
        AtomEnum::WM_HINTS,
        &wm_hints,
    );
}

fn detect_x11_scale(conn: &RustConnection, root: Window) -> f32 {
    if let Ok(cookie) = conn.get_property(
        false,
        root,
        AtomEnum::RESOURCE_MANAGER,
        AtomEnum::STRING,
        0,
        16 * 1024,
    ) && let Ok(reply) = cookie.reply()
        && let Ok(text) = std::str::from_utf8(&reply.value)
    {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Xft.dpi:")
                && let Ok(dpi) = rest.trim().parse::<f32>()
                && dpi.is_finite()
                && dpi >= 72.0
            {
                let raw = (dpi / 96.0).clamp(1.0, 2.0);
                // Snap cleanly to 0.5x steps (1.0, 1.5, 2.0).
                return (raw * 2.0).round() / 2.0;
            }
        }
    }
    1.0
}

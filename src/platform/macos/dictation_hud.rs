//! The Metal dictation HUD: a click-through, non-activating panel that
//! follows the active Space and draws the capsule with a Metal shader.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use core_graphics_types::geometry::CGSize;
use core_video::base::{CVOptionFlags, CVTimeStamp};
use core_video::display_link::{CVDisplayLink, CVDisplayLinkRef};
use core_video::r#return::CVReturn;
use gpui::App;
use metal::{
    CommandQueue, Device, MTLLoadAction, MTLPixelFormat, MTLPrimitiveType, MTLStoreAction,
    MetalLayer, RenderPassDescriptor, RenderPipelineDescriptor, RenderPipelineState,
};
use objc2::rc::Retained;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, msg_send};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSBackingStoreType, NSColor, NSCursor, NSEvent, NSFont,
    NSFontWeightSemibold, NSPanel, NSStatusWindowLevel, NSTextAlignment, NSTextField, NSView,
    NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use objc2_quartz_core::CALayer;

use crate::dictation_indicator::DictationIndicatorEvent;
use crate::hud_model::{
    CANCEL_BUTTON_HIT_HALF_Y, CANCEL_BUTTON_HIT_LEFT, CANCEL_BUTTON_HIT_RIGHT, CAPSULE_HEIGHT,
    CAPSULE_WIDTH, HOVER_CAPSULE_WIDTH, HudFrame as Uniforms, HudModel, HudNotice, WINDOW_HEIGHT,
    WINDOW_WIDTH,
};

/// Converts a point in window or screen space relative to `frame` into the
/// shader's centered base coordinates (`+x` right, `+y` down).
fn pointer_in_capsule_space(frame: NSRect, pointer: NSPoint, size_factor: f32) -> (f32, f32) {
    let scale = f64::from(size_factor.max(0.01));
    let center_x = frame.origin.x + frame.size.width / 2.0;
    let center_y = frame.origin.y + frame.size.height / 2.0;
    let x = ((pointer.x - center_x) / scale) as f32;
    let y = ((center_y - pointer.y) / scale) as f32;
    (x, y)
}

/// Returns `(pill_hovered, cancel_button_hovered)` for a pointer in capsule
/// coordinates while the HUD is in `Phase::Transcribing`. Hysteresis keeps the
/// pill steady once it widens to reveal the stop button.
fn hit_test_processing_pill(x: f32, y: f32, was_hovered: bool) -> (bool, bool) {
    if !x.is_finite() || !y.is_finite() {
        return (false, false);
    }
    let (half_x, half_y) = if was_hovered {
        (HOVER_CAPSULE_WIDTH * 0.5 + 6.0, CAPSULE_HEIGHT * 0.5 + 6.0)
    } else {
        (CAPSULE_WIDTH * 0.5 + 4.0, CAPSULE_HEIGHT * 0.5 + 4.0)
    };
    let pill_hovered = x.abs() <= half_x && y.abs() <= half_y;
    let button_hovered = pill_hovered
        && (CANCEL_BUTTON_HIT_LEFT..=CANCEL_BUTTON_HIT_RIGHT).contains(&x)
        && y.abs() <= CANCEL_BUTTON_HIT_HALF_Y;
    (pill_hovered, button_hovered)
}

fn cancel_button_view_rect(bounds: NSRect, size_factor: f32) -> NSRect {
    let scale = f64::from(size_factor.max(0.01));
    let center_x = bounds.origin.x + bounds.size.width / 2.0;
    let center_y = bounds.origin.y + bounds.size.height / 2.0;
    let left = center_x + f64::from(CANCEL_BUTTON_HIT_LEFT) * scale;
    let right = center_x + f64::from(CANCEL_BUTTON_HIT_RIGHT) * scale;
    let half_y = f64::from(CANCEL_BUTTON_HIT_HALF_Y) * scale;
    NSRect::new(
        NSPoint::new(left, center_y - half_y),
        NSSize::new((right - left).max(0.0), half_y * 2.0),
    )
}

struct CancelOverlayIvars {
    renderer: Arc<SharedRenderer>,
    pressed: Cell<bool>,
    on_cancel: Arc<dyn Fn() + Send + Sync>,
}

objc2::define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = CancelOverlayIvars]
    struct CancelOverlayView;

    impl CancelOverlayView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let pressed = self.ivars().renderer.can_cancel() && self.point_in_cancel_button(event);
            self.ivars().pressed.set(pressed);
            if pressed {
                self.ivars().renderer.set_hover_state(true, true, true);
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            if !self.ivars().pressed.get() {
                return;
            }
            let over = self.ivars().renderer.can_cancel() && self.point_in_cancel_button(event);
            self.ivars().renderer.set_hover_state(true, over, over);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let was_pressed = self.ivars().pressed.replace(false);
            if !was_pressed {
                return;
            }
            let should_cancel =
                self.ivars().renderer.can_cancel() && self.point_in_cancel_button(event);
            if should_cancel {
                self.ivars().renderer.set_hover_state(false, false, false);
                if let Some(window) = self.window() {
                    window.setIgnoresMouseEvents(true);
                }
                (self.ivars().on_cancel)();
            } else {
                self.ivars().renderer.set_hover_state(true, false, false);
            }
        }

        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            let bounds = self.bounds();
            let size_factor = crate::hud_settings::current().size.scale();
            let rect = cancel_button_view_rect(bounds, size_factor);
            self.addCursorRect_cursor(rect, &NSCursor::pointingHandCursor());
        }
    }
);

impl CancelOverlayView {
    fn new(
        mtm: MainThreadMarker,
        frame: NSRect,
        renderer: Arc<SharedRenderer>,
        on_cancel: Arc<dyn Fn() + Send + Sync>,
    ) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(CancelOverlayIvars {
            renderer,
            pressed: Cell::new(false),
            on_cancel,
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn point_in_cancel_button(&self, event: &NSEvent) -> bool {
        let location = self.convertPoint_fromView(event.locationInWindow(), None);
        let bounds = self.bounds();
        let size_factor = crate::hud_settings::current().size.scale();
        let (x, y) = pointer_in_capsule_space(bounds, location, size_factor);
        hit_test_processing_pill(x, y, true).1
    }

    fn is_pressed(&self) -> bool {
        self.ivars().pressed.get()
    }

    fn clear_pressed(&self) {
        self.ivars().pressed.set(false);
    }
}

pub struct DictationIndicatorUi {
    indicator: Option<MetalIndicator>,
    on_cancel_processing: Arc<dyn Fn() + Send + Sync>,
}

impl DictationIndicatorUi {
    pub fn new(on_cancel_processing: Arc<dyn Fn() + Send + Sync>) -> Self {
        let started = Instant::now();
        let indicator = match MetalIndicator::new(on_cancel_processing.clone()) {
            Ok(indicator) => {
                tracing::info!(
                    initialization_ms = started.elapsed().as_millis(),
                    "Metal dictation indicator prewarmed"
                );
                Some(indicator)
            }
            Err(error) => {
                tracing::error!(%error, "could not prewarm Metal dictation indicator");
                None
            }
        };
        Self {
            indicator,
            on_cancel_processing,
        }
    }

    pub fn handle(&mut self, event: DictationIndicatorEvent, _cx: &mut App) {
        if self.indicator.is_none()
            && matches!(
                event,
                DictationIndicatorEvent::Preparing | DictationIndicatorEvent::Started
            )
        {
            match MetalIndicator::new(self.on_cancel_processing.clone()) {
                Ok(indicator) => self.indicator = Some(indicator),
                Err(error) => {
                    tracing::error!(%error, "could not create Metal dictation indicator");
                    return;
                }
            }
        }
        if let Some(indicator) = &mut self.indicator {
            indicator.handle(event);
        }
    }

    pub fn follow_pointer(&mut self, _cx: &mut App) {
        if let Some(indicator) = &mut self.indicator {
            indicator.maintain();
        }
    }

    /// Finished, hidden and not drawing: only a new event can change it.
    pub fn is_at_rest(&self) -> bool {
        self.indicator
            .as_ref()
            .is_none_or(MetalIndicator::is_at_rest)
    }
}

struct MetalIndicator {
    window: Retained<NSPanel>,
    /// A written notice over the capsule, such as "No audio".
    notice: Retained<NSTextField>,
    notice_style: Option<(u32, bool, u32, crate::i18n::Language)>,
    /// Transparent hit target for clicking the hover stop button while transcribing.
    cancel_view: Retained<CancelOverlayView>,
    tooltip_language: Option<crate::i18n::Language>,
    hovered: bool,
    over_cancel: bool,
    renderer: Arc<SharedRenderer>,
    display_link: CVDisplayLink,
    display_link_context: *const SharedRenderer,
    visibility: crate::overlay_visibility::OverlayVisibility,
}

impl MetalIndicator {
    fn new(on_cancel_processing: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        let mtm = MainThreadMarker::new().ok_or("indicator must be created on the main thread")?;
        let renderer = Arc::new(SharedRenderer::new()?);
        let frame = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(f64::from(WINDOW_WIDTH), f64::from(WINDOW_HEIGHT)),
        );
        let window = NSPanel::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            frame,
            NSWindowStyleMask::Borderless
                | NSWindowStyleMask::UtilityWindow
                | NSWindowStyleMask::NonactivatingPanel
                | NSWindowStyleMask::FullSizeContentView,
            NSBackingStoreType::Buffered,
            false,
        );
        let view = NSView::initWithFrame(mtm.alloc(), frame);
        view.setWantsLayer(true);
        let metal_layer = renderer.layer();
        let cocoa_layer = unsafe { &*metal_layer.cast::<CALayer>() };
        cocoa_layer.setOpaque(false);
        view.setLayer(Some(cocoa_layer));
        // The Metal view hosts its layer, so the notice and cancel hit view are
        // its siblings in a plain container rather than its subviews.
        let resizing = NSAutoresizingMaskOptions::ViewWidthSizable
            | NSAutoresizingMaskOptions::ViewHeightSizable;
        view.setAutoresizingMask(resizing);
        let container = NSView::initWithFrame(mtm.alloc(), frame);
        container.addSubview(&view);
        let notice = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        notice.setAlignment(NSTextAlignment::Center);
        notice.setAlphaValue(0.0);
        container.addSubview(&notice);
        let cancel_view =
            CancelOverlayView::new(mtm, frame, renderer.clone(), on_cancel_processing);
        cancel_view.setAutoresizingMask(resizing);
        container.addSubview(&cancel_view);
        window.setContentView(Some(&container));
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setOpaque(false);
        window.setIgnoresMouseEvents(true);
        window.setBecomesKeyOnlyIfNeeded(true);
        window.setHasShadow(false);
        window.setHidesOnDeactivate(false);
        window.setCanHide(false);
        window.setLevel(NSStatusWindowLevel);
        window.setCollectionBehavior(crate::overlay_visibility::collection_behavior());
        unsafe { window.setReleasedWhenClosed(false) };

        let display_link = CVDisplayLink::from_active_cg_displays()
            .map_err(|status| format!("could not create display link: {status}"))?;
        let display_link_context = Arc::into_raw(renderer.clone());
        if let Err(status) = unsafe {
            display_link.set_output_callback(
                display_link_callback,
                display_link_context.cast_mut().cast::<c_void>(),
            )
        } {
            unsafe { drop(Arc::from_raw(display_link_context)) };
            return Err(format!("could not configure display link: {status}"));
        }

        let mut indicator = Self {
            window,
            notice,
            notice_style: None,
            cancel_view,
            tooltip_language: None,
            hovered: false,
            over_cancel: false,
            renderer,
            display_link,
            display_link_context,
            visibility: crate::overlay_visibility::OverlayVisibility::new(),
        };
        indicator.position_on_selected_screen();
        Ok(indicator)
    }

    fn handle(&mut self, event: DictationIndicatorEvent) {
        if matches!(
            event,
            DictationIndicatorEvent::Preparing | DictationIndicatorEvent::Started
        ) {
            self.position_on_selected_screen();
            self.visibility.update(&mut self.window, true);
            tracing::info!("Metal dictation indicator presentation requested");
        }
        // Present first, then update pure CPU animation state (never waiting on GPU).
        self.renderer.handle(event);
        if !self.renderer.can_cancel() {
            self.clear_hover_interaction();
        }
        if self.renderer.is_active()
            && !self.display_link.is_running()
            && let Err(status) = self.display_link.start()
        {
            tracing::error!(status, "could not start indicator display link");
        }
    }

    fn clear_hover_interaction(&mut self) {
        if self.hovered
            || self.over_cancel
            || self.cancel_view.is_pressed()
            || !self.window.ignoresMouseEvents()
        {
            self.hovered = false;
            self.over_cancel = false;
            self.cancel_view.clear_pressed();
            self.renderer.set_hover_state(false, false, false);
            self.window.setIgnoresMouseEvents(true);
        }
    }

    fn update_cancel_hover(&mut self) {
        if !self.renderer.can_cancel() || !self.visibility.is_ordered() {
            self.clear_hover_interaction();
            return;
        }
        let language = crate::i18n::language();
        if self.tooltip_language != Some(language) {
            self.cancel_view
                .setToolTip(Some(&NSString::from_str(crate::i18n::t(
                    "Stop transcribing and save audio to History",
                ))));
            self.tooltip_language = Some(language);
        }
        let size_factor = crate::hud_settings::current().size.scale();
        let (x, y) =
            pointer_in_capsule_space(self.window.frame(), NSEvent::mouseLocation(), size_factor);
        let (hovered, over_cancel) = hit_test_processing_pill(x, y, self.hovered);
        let pressed = self.cancel_view.is_pressed();
        let effective_hovered = hovered || pressed;
        let effective_pressed = pressed && over_cancel;
        if effective_hovered != self.hovered || over_cancel != self.over_cancel || pressed {
            self.hovered = effective_hovered;
            self.over_cancel = over_cancel;
            self.renderer
                .set_hover_state(effective_hovered, over_cancel, effective_pressed);
        }
        let ignores_mouse = !(over_cancel || pressed);
        if self.window.ignoresMouseEvents() != ignores_mouse {
            self.window.setIgnoresMouseEvents(ignores_mouse);
        }
    }

    /// Shows the renderer's written notice at the capsule's own opacity.
    fn update_notice(&mut self) {
        let (code, alpha) = self.renderer.notice();
        if code == 0 {
            self.notice_style = None;
            self.notice.setAlphaValue(0.0);
            return;
        }
        let preferences = crate::hud_settings::current();
        let dark = preferences
            .appearance
            .is_dark(crate::appearance::system_is_dark());
        let style = (
            code,
            dark,
            preferences.size.scale().to_bits(),
            crate::i18n::language(),
        );
        if self.notice_style != Some(style) {
            let text = if code == HudNotice::NoAudio.code() {
                crate::i18n::t("No audio")
            } else {
                crate::i18n::t("Low audio")
            };
            self.notice.setStringValue(&NSString::from_str(text));
            let ink = if dark {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.86, 0.86, 0.86, 1.0)
            } else {
                // Jenipapo on the Tabatinga capsule.
                NSColor::colorWithSRGBRed_green_blue_alpha(0.106, 0.165, 0.227, 1.0)
            };
            self.notice.setTextColor(Some(&ink));
            self.layout_notice();
            self.notice_style = Some(style);
        }
        self.notice.setAlphaValue(f64::from(alpha));
    }

    fn layout_notice(&self) {
        let size_factor = crate::hud_settings::current().size.scale();
        let font_size = f64::from(7.5 * size_factor);
        unsafe {
            self.notice.setFont(Some(&NSFont::systemFontOfSize_weight(
                font_size,
                NSFontWeightSemibold,
            )));
        }
        let frame = self.window.frame();
        let height = font_size * 1.35;
        self.notice.setFrame(NSRect::new(
            NSPoint::new(0.0, (frame.size.height - height) / 2.0),
            NSSize::new(frame.size.width, height),
        ));
    }

    /// A maintenance pass after the renderer finished stopped the display
    /// link and hid the panel, so further passes would change nothing.
    fn is_at_rest(&self) -> bool {
        !self.renderer.is_active()
            && !self.display_link.is_running()
            && !self.visibility.is_ordered()
    }

    fn maintain(&mut self) {
        self.update_notice();
        if self.renderer.is_active() {
            if !self.hovered && !self.cancel_view.is_pressed() {
                self.position_on_selected_screen();
            }
            if self.renderer.has_live_work() {
                self.visibility.update(&mut self.window, true);
            } else {
                self.visibility.maintain_fading(&mut self.window);
            }
            self.update_cancel_hover();
        } else {
            self.clear_hover_interaction();
            if self.display_link.is_running() {
                let _ = self.display_link.stop();
            }
            self.visibility.update(&mut self.window, false);
        }
    }

    fn position_on_selected_screen(&mut self) {
        let preferences = crate::hud_settings::current();
        let Some(screen) = crate::hud_screen::resolve(preferences) else {
            return;
        };
        let size_factor = preferences.size.scale();
        let window_width = f64::from(WINDOW_WIDTH * size_factor);
        let window_height = f64::from(WINDOW_HEIGHT * size_factor);
        let frame = self.window.frame();
        if (frame.size.width - window_width).abs() > 0.01
            || (frame.size.height - window_height).abs() > 0.01
        {
            self.window
                .setContentSize(NSSize::new(window_width, window_height));
            self.layout_notice();
            self.window.invalidateCursorRectsForView(&self.cancel_view);
        }
        self.renderer
            .set_viewport(screen.backing_scale, size_factor);
        let visible = screen.visible_frame;
        let top_left = NSPoint::new(
            visible.origin.x + (visible.size.width - window_width) / 2.0,
            preferences.position.window_top(
                visible.origin.y,
                visible.size.height,
                window_height,
                f64::from(CAPSULE_HEIGHT * size_factor),
                f64::from(preferences.edge_distance),
            ),
        );
        let frame = self.window.frame();
        if (frame.origin.x - top_left.x).abs() > 0.5
            || (frame.origin.y + frame.size.height - top_left.y).abs() > 0.5
        {
            self.window.setFrameTopLeftPoint(top_left);
        }
    }
}

impl Drop for MetalIndicator {
    fn drop(&mut self) {
        let _ = self.display_link.stop();
        unsafe { drop(Arc::from_raw(self.display_link_context)) };
        self.window.close();
    }
}

extern "C" fn display_link_callback(
    _display_link: CVDisplayLinkRef,
    _now: *const CVTimeStamp,
    _output_time: *const CVTimeStamp,
    _flags_in: CVOptionFlags,
    _flags_out: *mut CVOptionFlags,
    context: *mut c_void,
) -> CVReturn {
    // Drain ObjC autoreleased Metal objects (CAMetalDrawable, MTLCommandBuffer,
    // MTLRenderPassDescriptor, encoders) on every CVDisplayLink frame.
    objc2::rc::autoreleasepool(|_| {
        let renderer = unsafe { &*context.cast::<SharedRenderer>() };
        renderer.draw();
    });
    0
}

struct MetalGpu {
    command_queue: CommandQueue,
    layer: MetalLayer,
    pipeline: RenderPipelineState,
    viewport: Option<(f32, f32)>,
}

impl MetalGpu {
    fn set_viewport(&mut self, scale: f32, size_factor: f32) {
        let next = (scale, size_factor);
        if self.viewport == Some(next) {
            return;
        }
        self.viewport = Some(next);
        self.layer.set_contents_scale(f64::from(scale));
        self.layer.set_drawable_size(CGSize::new(
            f64::from(WINDOW_WIDTH * scale * size_factor),
            f64::from(WINDOW_HEIGHT * scale * size_factor),
        ));
    }

    fn draw_with(
        &self,
        uniforms: &Uniforms,
        next_drawable: impl FnOnce(&MetalLayer) -> Option<&metal::MetalDrawableRef>,
    ) {
        let Some(drawable) = next_drawable(&self.layer) else {
            return;
        };
        let descriptor = RenderPassDescriptor::new();
        let attachment = descriptor.color_attachments().object_at(0).unwrap();
        attachment.set_texture(Some(drawable.texture()));
        attachment.set_load_action(MTLLoadAction::Clear);
        attachment.set_clear_color(metal::MTLClearColor::new(0.0, 0.0, 0.0, 0.0));
        attachment.set_store_action(MTLStoreAction::Store);

        let command_buffer = self.command_queue.new_command_buffer();
        let encoder = command_buffer.new_render_command_encoder(descriptor);
        encoder.set_render_pipeline_state(&self.pipeline);
        encoder.set_fragment_bytes(
            0,
            std::mem::size_of::<Uniforms>() as u64,
            (uniforms as *const Uniforms).cast::<c_void>(),
        );
        encoder.draw_primitives(MTLPrimitiveType::Triangle, 0, 3);
        encoder.end_encoding();
        command_buffer.present_drawable(drawable);
        command_buffer.commit();
    }
}

struct SharedRenderer {
    renderer: Mutex<MetalRenderer>,
    /// Separate lock for Metal drawable acquisition and command encoding so the
    /// main UI thread's `handle()` never blocks behind a stalled `next_drawable()`.
    gpu: Mutex<MetalGpu>,
    active: AtomicBool,
    live_work: AtomicBool,
    can_cancel: AtomicBool,
    /// The notice code and its opacity's bits, published after each frame
    /// so the UI thread never waits on the render lock.
    notice_code: AtomicU32,
    notice_alpha: AtomicU32,
}

// Metal command queues and layers are designed for cross-thread submission. Access to mutable
// renderer state is serialized, and AppKit objects never leave the main thread.
unsafe impl Send for SharedRenderer {}
unsafe impl Sync for SharedRenderer {}

impl SharedRenderer {
    fn new() -> Result<Self, String> {
        let mut renderer = MetalRenderer::new()?;
        let gpu = renderer
            .gpu
            .take()
            .expect("MetalRenderer starts with GPU resources");
        Ok(Self {
            renderer: Mutex::new(renderer),
            gpu: Mutex::new(gpu),
            active: AtomicBool::new(false),
            live_work: AtomicBool::new(false),
            can_cancel: AtomicBool::new(false),
            notice_code: AtomicU32::new(0),
            notice_alpha: AtomicU32::new(0),
        })
    }

    fn publish_notice(&self, renderer: &MetalRenderer) {
        let (code, alpha) = renderer.notice_state(Instant::now());
        self.notice_code.store(code, Ordering::Release);
        self.notice_alpha.store(alpha.to_bits(), Ordering::Release);
    }

    fn notice(&self) -> (u32, f32) {
        (
            self.notice_code.load(Ordering::Acquire),
            f32::from_bits(self.notice_alpha.load(Ordering::Acquire)),
        )
    }

    fn layer(&self) -> *const metal::MetalLayerRef {
        self.gpu.lock().unwrap().layer.as_ref()
    }

    fn handle(&self, event: DictationIndicatorEvent) {
        let mut renderer = self.renderer.lock().unwrap();
        renderer.handle(event);
        renderer.state_generation = renderer.state_generation.wrapping_add(1);
        self.publish_notice(&renderer);
        let has_work = renderer.capture_phase.is_some() || !renderer.jobs.is_empty();
        self.live_work.store(has_work, Ordering::Release);
        self.can_cancel
            .store(renderer.can_cancel_processing(), Ordering::Release);
        if renderer.should_be_active() {
            self.active.store(true, Ordering::Release);
        }
    }

    fn set_hover_state(&self, hovered: bool, cancel_hovered: bool, cancel_pressed: bool) {
        if let Ok(mut renderer) = self.renderer.try_lock() {
            renderer.set_hover_state(hovered, cancel_hovered, cancel_pressed);
        }
    }

    fn set_viewport(&self, scale: f32, size_factor: f32) {
        // A drawable can be unavailable during a Space/display transition.
        // Never block the UI's visibility repair behind that render operation;
        // the next maintenance tick retries the latest viewport preferences.
        if let Ok(mut renderer) = self.renderer.try_lock() {
            renderer.set_viewport(scale, size_factor);
        }
        if let Ok(mut gpu) = self.gpu.try_lock() {
            gpu.set_viewport(scale, size_factor);
        }
    }

    fn draw(&self) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let ((uniforms, keep_rendering), generation) = {
            let mut renderer = self.renderer.lock().unwrap();
            let step = renderer.step_frame(Instant::now());
            self.publish_notice(&renderer);
            self.can_cancel
                .store(renderer.can_cancel_processing(), Ordering::Release);
            (step, renderer.state_generation)
        };
        if let Ok(gpu) = self.gpu.lock() {
            gpu.draw_with(&uniforms, |layer| layer.next_drawable());
        }
        if !keep_rendering {
            let renderer = self.renderer.lock().unwrap();
            if renderer.state_generation == generation && !renderer.should_be_active() {
                self.active.store(false, Ordering::Release);
            }
        }
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn has_live_work(&self) -> bool {
        self.live_work.load(Ordering::Acquire)
    }

    fn can_cancel(&self) -> bool {
        self.can_cancel.load(Ordering::Acquire)
    }
}

struct MetalRenderer {
    gpu: Option<MetalGpu>,
    model: HudModel,
}

impl std::ops::Deref for MetalRenderer {
    type Target = HudModel;

    fn deref(&self) -> &HudModel {
        &self.model
    }
}

impl std::ops::DerefMut for MetalRenderer {
    fn deref_mut(&mut self) -> &mut HudModel {
        &mut self.model
    }
}

impl MetalRenderer {
    fn new() -> Result<Self, String> {
        let device = Device::system_default().ok_or("Metal is unavailable")?;
        let layer = MetalLayer::new();
        layer.set_device(&device);
        layer.set_pixel_format(MTLPixelFormat::BGRA8Unorm);
        layer.set_opaque(false);
        layer.set_presents_with_transaction(false);
        layer.set_display_sync_enabled(true);
        layer.set_contents_scale(2.0);
        layer.set_drawable_size(CGSize::new(
            f64::from(WINDOW_WIDTH * 2.0),
            f64::from(WINDOW_HEIGHT * 2.0),
        ));

        let shader: &[u8] =
            include_bytes!(concat!(env!("OUT_DIR"), "/dictation_indicator.metallib"));
        #[cfg(test)]
        let library = if shader == b"HEX_SHADER_STUB" {
            // The opt-in test build can lack Xcode's offline Metal compiler.
            // Compile the real shader on the GPU for tests, never in releases.
            device.new_library_with_source(
                include_str!("dictation_indicator.metal"),
                &metal::CompileOptions::new(),
            )
        } else {
            device.new_library_with_data(shader)
        };
        #[cfg(not(test))]
        let library = device.new_library_with_data(shader);
        let library =
            library.map_err(|error| format!("could not load indicator shader: {error}"))?;
        let vertex = library
            .get_function("indicator_vertex", None)
            .map_err(|error| format!("could not load indicator vertex shader: {error}"))?;
        let fragment = library
            .get_function("indicator_fragment", None)
            .map_err(|error| format!("could not load indicator fragment shader: {error}"))?;
        let descriptor = RenderPipelineDescriptor::new();
        descriptor.set_vertex_function(Some(&vertex));
        descriptor.set_fragment_function(Some(&fragment));
        descriptor
            .color_attachments()
            .object_at(0)
            .ok_or("indicator pipeline has no color attachment")?
            .set_pixel_format(MTLPixelFormat::BGRA8Unorm);
        let pipeline = device
            .new_render_pipeline_state(&descriptor)
            .map_err(|error| format!("could not create indicator pipeline: {error}"))?;
        Ok(Self {
            gpu: Some(MetalGpu {
                command_queue: device.new_command_queue(),
                layer,
                pipeline,
                viewport: None,
            }),
            model: HudModel::new(),
        })
    }

    fn set_viewport(&mut self, scale: f32, size_factor: f32) {
        self.model.set_viewport(scale, size_factor);
        if let Some(gpu) = &mut self.gpu {
            gpu.set_viewport(scale, size_factor);
        }
    }

    #[cfg(test)]
    fn draw_with(
        &mut self,
        now: Instant,
        next_drawable: impl FnOnce(&metal::MetalLayerRef) -> Option<&metal::MetalDrawableRef>,
    ) -> bool {
        let (uniforms, keep_rendering) = self.step_frame(now);
        if let Some(gpu) = &self.gpu {
            gpu.draw_with(&uniforms, |layer| next_drawable(layer.as_ref()));
        }
        keep_rendering
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hud_model::*;
    use std::time::Duration;

    #[test]
    fn voice_reaction_is_bounded_quiet_at_rest_and_rejects_invalid_levels() {
        for level in [0.0, 0.01, VOICE_NOISE_FLOOR, -1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(recording_width(level), CAPSULE_WIDTH);
        }
        assert!(recording_width(0.15) > CAPSULE_WIDTH);
        assert!(recording_width(0.5) > recording_width(0.15));
        assert_eq!(recording_width(1.0), CAPSULE_WIDTH + VOICE_WIDTH_GAIN);
        assert_eq!(recording_width(100.0), CAPSULE_WIDTH + VOICE_WIDTH_GAIN);
        // Preserve the shader's viewport margins and the configured edge distance.
        assert!(recording_width(1.0) < WINDOW_WIDTH - 32.0);
    }

    #[test]
    fn voice_reaction_smoothly_expands_and_returns_to_rest_across_frame_rates() {
        for rate in [30, 60, 120] {
            let mut width = Spring::new(CAPSULE_WIDTH);
            let loud_width = recording_width(1.0);
            let mut previous = width.value;
            for _ in 0..rate / 4 {
                width.step_critical(loud_width, 1.0 / rate as f32, GEOMETRY_ANGULAR_FREQUENCY);
                assert!((previous..=loud_width).contains(&width.value));
                previous = width.value;
            }
            assert!(width.value > loud_width - 0.3);
            // Let the existing velocity settle before checking the release curve.
            for _ in 0..rate {
                width.step_critical(loud_width, 1.0 / rate as f32, GEOMETRY_ANGULAR_FREQUENCY);
            }
            previous = width.value;
            for _ in 0..rate / 2 {
                width.step_critical(
                    recording_width(0.0),
                    1.0 / rate as f32,
                    GEOMETRY_ANGULAR_FREQUENCY,
                );
                assert!((CAPSULE_WIDTH..=previous).contains(&width.value));
                previous = width.value;
            }
            assert!(width.value < CAPSULE_WIDTH + 0.02);
        }
    }

    #[test]
    fn cold_and_warm_recordings_react_to_voice_in_rendered_frames() {
        for cold in [false, true] {
            let mut renderer = MetalRenderer::new().expect("local macOS checks require Metal");
            if cold {
                renderer.handle(DictationIndicatorEvent::Preparing);
                let start = Instant::now();
                for frame in 1..=10 {
                    renderer.draw_with(start + Duration::from_millis(16 * frame), |_| None);
                }
            }
            renderer.handle(DictationIndicatorEvent::Started);
            let start = Instant::now();
            for frame in 1..=30u64 {
                renderer.handle(DictationIndicatorEvent::Meter {
                    average: 0.05,
                    peak: 0.3,
                });
                renderer.last_meter = Some(start + Duration::from_millis(16 * frame));
                renderer.draw_with(start + Duration::from_millis(16 * frame), |_| None);
            }
            assert!(
                renderer.average.value > 0.2,
                "cold={cold} average={}",
                renderer.average.value
            );
            assert!(
                renderer.width.value > CAPSULE_WIDTH + 1.0,
                "cold={cold} width={}",
                renderer.width.value
            );
        }
    }

    #[test]
    fn voice_reaction_only_uses_fresh_samples_from_an_active_recording() {
        let mut renderer = MetalRenderer::new().expect("local macOS checks require Metal");
        let meter = DictationIndicatorEvent::Meter {
            average: 0.05,
            peak: 0.2,
        };
        renderer.handle(DictationIndicatorEvent::Preparing);
        renderer.handle(meter);
        assert!(renderer.last_meter.is_none());
        renderer.handle(DictationIndicatorEvent::Started);
        renderer.handle(meter);
        let sampled = renderer.last_meter.unwrap();
        let (average, peak) = renderer.recording_meter(sampled, true);
        assert!((average - 0.45).abs() < 0.0001);
        assert!((peak - 0.6).abs() < 0.0001);
        assert_eq!(renderer.recording_meter(sampled, false), (0.0, 0.0));
        assert_eq!(
            renderer.recording_meter(sampled + METER_STALE_AFTER, true),
            (0.0, 0.0)
        );

        renderer.handle(DictationIndicatorEvent::Submitted { job_id: 7 });
        renderer.handle(meter);
        assert_eq!(renderer.recording_meter(sampled, true), (0.0, 0.0));
        assert_eq!(renderer.last_meter, Some(sampled));
        renderer.handle(DictationIndicatorEvent::Started);
        assert_eq!(renderer.recording_meter(Instant::now(), true), (0.0, 0.0));
        renderer.handle(DictationIndicatorEvent::Meter {
            average: f32::NAN,
            peak: f32::INFINITY,
        });
        assert_eq!(renderer.recording_meter(Instant::now(), true), (0.0, 0.0));
        renderer.handle(meter);
        renderer.handle(DictationIndicatorEvent::Cancelled);
        assert_eq!(renderer.recording_meter(Instant::now(), true), (0.0, 0.0));
    }

    #[test]
    fn recording_warns_at_once_about_a_silent_or_quiet_microphone() {
        let mut renderer = MetalRenderer::new().expect("local macOS checks require Metal");
        renderer.handle(DictationIndicatorEvent::Started);
        let start = Instant::now();
        renderer.phase_started = start;
        let feed = |renderer: &mut MetalRenderer, from_ms: u64, to_ms: u64, peak: f32| {
            for ms in (from_ms..to_ms).step_by(20) {
                renderer
                    .peak_history
                    .push_back((start + Duration::from_millis(ms), peak));
            }
        };
        let at = |ms: u64| start + Duration::from_millis(ms);

        // Nothing is judged in the first second.
        feed(&mut renderer, 0, 900, 0.0);
        assert_eq!(renderer.live_notice_for(at(900)), None);
        // A muted or disconnected microphone: a second of digital silence.
        feed(&mut renderer, 900, 1_200, 0.0);
        assert_eq!(
            renderer.live_notice_for(at(1_200)),
            Some(HudNotice::NoAudio)
        );
        // No samples arriving at all is the same.
        renderer.peak_history.clear();
        assert_eq!(
            renderer.live_notice_for(at(1_200)),
            Some(HudNotice::NoAudio)
        );

        // Faint room sound is not "No audio", but stays "Low audio" once
        // the speaker had time to talk.
        feed(&mut renderer, 0, 2_000, 0.004);
        assert_eq!(renderer.live_notice_for(at(2_000)), None);
        feed(&mut renderer, 2_000, 2_600, 0.004);
        assert_eq!(
            renderer.live_notice_for(at(2_600)),
            Some(HudNotice::LowAudio)
        );
        // Normal speech clears it immediately.
        feed(&mut renderer, 2_600, 2_700, 0.2);
        assert_eq!(renderer.live_notice_for(at(2_700)), None);

        // Never outside recording.
        renderer.handle(DictationIndicatorEvent::Submitted { job_id: 1 });
        renderer.peak_history.clear();
        assert_eq!(renderer.live_notice_for(at(5_000)), None);
    }

    #[test]
    fn entrance_reaches_recording_state_in_about_250ms_without_overshoot() {
        let simulate = |frame_rate: usize| {
            let mut opacity = Spring::new(0.0);
            let mut scale = Spring::new(HIDDEN_SCALE);
            let mut softness = Spring::new(HIDDEN_SOFTNESS);
            for _ in 0..frame_rate / 4 {
                let dt = 1.0 / frame_rate as f32;
                opacity.step_critical(1.0, dt, ENTRANCE_ANGULAR_FREQUENCY);
                scale.step_critical(1.0, dt, ENTRANCE_ANGULAR_FREQUENCY);
                softness.step_critical(0.0, dt, ENTRANCE_ANGULAR_FREQUENCY);
                assert!((0.0..=1.0).contains(&opacity.value));
                assert!((HIDDEN_SCALE..=1.0).contains(&scale.value));
                assert!((0.0..=HIDDEN_SOFTNESS).contains(&softness.value));
            }
            (opacity.value, scale.value, softness.value)
        };

        let at_60_hz = simulate(60);
        let at_120_hz = simulate(120);
        assert!((at_60_hz.0 - at_120_hz.0).abs() < 0.000_01);
        assert!((at_60_hz.1 - at_120_hz.1).abs() < 0.000_01);
        assert!((at_60_hz.2 - at_120_hz.2).abs() < 0.000_01);
        assert!(at_60_hz.0 >= 0.98);
        assert!(at_60_hz.1 >= 0.996);
        assert!(at_60_hz.2 <= 0.08);
    }

    #[test]
    fn lifecycle_exit_is_monotonic_and_visually_gone_in_about_250ms() {
        let mut opacity = Spring::new(1.0);
        let mut scale = Spring::new(1.0);
        let mut softness = Spring::new(0.0);
        let mut previous = (opacity.value, scale.value, softness.value);

        for _ in 0..15 {
            opacity.step_critical(0.0, 1.0 / 60.0, EXIT_ANGULAR_FREQUENCY);
            scale.step_critical(HIDDEN_SCALE, 1.0 / 60.0, EXIT_ANGULAR_FREQUENCY);
            softness.step_critical(HIDDEN_SOFTNESS, 1.0 / 60.0, EXIT_ANGULAR_FREQUENCY);
            assert!((0.0..=previous.0).contains(&opacity.value));
            assert!((HIDDEN_SCALE..=previous.1).contains(&scale.value));
            assert!((previous.2..=HIDDEN_SOFTNESS).contains(&softness.value));
            previous = (opacity.value, scale.value, softness.value);
        }

        assert!(opacity.value < 0.02);
        assert!((scale.value - HIDDEN_SCALE).abs() < 0.004);
        assert!((softness.value - HIDDEN_SOFTNESS).abs() < 0.08);
    }

    #[test]
    fn completion_has_a_visible_bloom_before_exit() {
        assert_eq!(
            Phase::Completed.visible_duration(),
            Some(Duration::from_millis(240))
        );
    }

    #[test]
    fn recording_flash_starts_bright_and_settles_without_a_second_pulse() {
        let samples =
            [0, 70, 280, 560, 1_120].map(|millis| recording_flash(Duration::from_millis(millis)));

        assert_eq!(samples[0], 1.0);
        assert!(samples.windows(2).all(|pair| pair[0] > pair[1]));
        assert!((samples[2] - 0.5).abs() < 0.000_1);
        assert!((samples[3] - 0.25).abs() < 0.000_1);
        assert!(samples[4] < 0.07);
    }

    #[test]
    fn only_recording_flashes() {
        assert_eq!(recording_flash_for(Phase::Recording, Duration::ZERO), 1.0);
        assert_eq!(recording_flash_for(Phase::Preparing, Duration::ZERO), 0.0);
        assert_eq!(
            recording_flash_for(Phase::Transcribing, Duration::ZERO),
            0.0
        );
    }

    #[test]
    fn rust_uniform_layout_matches_metal() {
        assert_eq!(std::mem::size_of::<Uniforms>(), 144);
        assert_eq!(std::mem::align_of::<Uniforms>(), 8);
        assert_eq!(std::mem::offset_of!(Uniforms, sphere_outline), 92);
        assert_eq!(std::mem::offset_of!(Uniforms, recording_flash), 100);
        assert_eq!(std::mem::offset_of!(Uniforms, preparing), 104);
        assert_eq!(std::mem::offset_of!(Uniforms, recording_hue_shift), 108);
        assert_eq!(std::mem::offset_of!(Uniforms, transcription_hue_shift), 112);
        assert_eq!(std::mem::offset_of!(Uniforms, brightness), 116);
        assert_eq!(std::mem::offset_of!(Uniforms, light), 120);
        assert_eq!(std::mem::offset_of!(Uniforms, cancel_reveal), 128);
        assert_eq!(std::mem::offset_of!(Uniforms, cancel_hover), 132);
        assert_eq!(std::mem::offset_of!(Uniforms, cancel_pressed), 136);
    }

    #[test]
    fn pending_completion_cannot_replace_a_new_recording_phase() {
        assert_eq!(
            active_phase(Some(CapturePhase::Recording), 0),
            Some(Phase::Recording)
        );
        assert_eq!(
            active_phase(Some(CapturePhase::Recording), 2),
            Some(Phase::Recording)
        );
        assert_eq!(
            active_phase(Some(CapturePhase::Preparing), 2),
            Some(Phase::Preparing)
        );
        assert_eq!(active_phase(None, 2), Some(Phase::Transcribing));
        assert_eq!(active_phase(None, 0), None);
    }

    #[test]
    fn recovery_stops_for_terminal_fades_but_preserves_other_pending_work() {
        let shared = SharedRenderer::new().expect("local macOS checks require Metal");
        shared.handle(DictationIndicatorEvent::Started);
        assert!(shared.has_live_work());
        shared.handle(DictationIndicatorEvent::Submitted { job_id: 7 });
        shared.handle(DictationIndicatorEvent::Started);
        shared.handle(DictationIndicatorEvent::Cancelled);
        assert!(
            shared.has_live_work(),
            "an accepted job still needs its HUD"
        );
        shared.handle(DictationIndicatorEvent::JobCancelled { job_id: 7 });
        assert!(!shared.has_live_work());
        assert!(
            shared.is_active(),
            "the terminal fade may still be rendering"
        );
        shared.handle(DictationIndicatorEvent::Preparing);
        assert!(
            shared.has_live_work(),
            "a new capture can recover the panel"
        );
    }

    #[test]
    fn ready_lights_the_opening_capsule_without_replaying_its_entrance() {
        let mut renderer = MetalRenderer::new().expect("local macOS checks require Metal");
        renderer.handle(DictationIndicatorEvent::Started);
        renderer.handle(DictationIndicatorEvent::Submitted { job_id: 7 });
        renderer.handle(DictationIndicatorEvent::Preparing);
        renderer.opacity.reset(0.8);
        renderer.visual_scale.reset(0.96);
        renderer.handle(DictationIndicatorEvent::JobCompleted { job_id: 7 });
        assert_eq!(renderer.phase, Phase::Preparing);
        assert_eq!(renderer.preparing, 1.0);
        assert!(!renderer.completion_pending);
        renderer.handle(DictationIndicatorEvent::Started);
        assert_eq!(renderer.phase, Phase::Recording);
        assert_eq!(renderer.preparing, 0.0);
        assert_eq!(renderer.opacity.value, 0.8);
        assert_eq!(renderer.visual_scale.value, 0.96);
        assert_eq!(renderer.width.value, CAPSULE_WIDTH);

        renderer.handle(DictationIndicatorEvent::Preparing);
        renderer.handle(DictationIndicatorEvent::Cancelled);
        assert_eq!(
            renderer.preparing, 1.0,
            "cancel must not flash red while the gray capsule exits"
        );
        assert_eq!(renderer.capture_phase, None);
    }

    #[test]
    fn transcription_transition_settles_before_completion() {
        let mut processing = Spring::new(0.0);
        for _ in 0..15 {
            processing.step_critical(1.0, 1.0 / 60.0, GEOMETRY_ANGULAR_FREQUENCY);
        }
        assert!(processing.value > 0.98);
        assert_eq!(PROCESSING_MORPH_DURATION, Duration::from_millis(250));
    }

    #[test]
    fn transcription_keeps_the_capsule_width() {
        let mut renderer = MetalRenderer::new().expect("local macOS checks require Metal");
        renderer.handle(DictationIndicatorEvent::Started);
        renderer.handle(DictationIndicatorEvent::Submitted { job_id: 1 });
        renderer.handle(DictationIndicatorEvent::Transcribing { job_id: 1 });
        let start = Instant::now();
        for frame in 1..=30 {
            renderer.draw_with(start + Duration::from_millis(frame * 16), |_| None);
        }
        assert!(matches!(renderer.phase, Phase::Transcribing));
        assert!(renderer.width.value > CAPSULE_WIDTH - 0.5);
    }

    #[test]
    fn missing_drawables_preserve_recording_and_pending_transcription() {
        let mut renderer = MetalRenderer::new().expect("local macOS checks require Metal");
        renderer.handle(DictationIndicatorEvent::Started);
        let started = renderer.phase_started;
        for frame in 0..120 {
            assert!(renderer.draw_with(started + Duration::from_millis(frame * 16), |_| None));
        }
        renderer.handle(DictationIndicatorEvent::Submitted { job_id: 99 });
        renderer.handle(DictationIndicatorEvent::Transcribing { job_id: 99 });
        let started = renderer.phase_started;
        renderer.last_frame = started;
        for frame in 0..120 {
            assert!(renderer.draw_with(started + Duration::from_millis(frame * 16), |_| None));
        }
        assert_eq!(renderer.phase, Phase::Transcribing);
        assert!(renderer.jobs.contains_key(&99));
    }

    #[test]
    fn missing_drawables_do_not_keep_cancelled_or_completed_huds_alive() {
        for terminal in [
            DictationIndicatorEvent::Cancelled,
            DictationIndicatorEvent::Discarded,
            DictationIndicatorEvent::Failed,
            DictationIndicatorEvent::JobCompleted { job_id: 99 },
        ] {
            let mut renderer = MetalRenderer::new().expect("local macOS checks require Metal");
            renderer.handle(DictationIndicatorEvent::Started);
            renderer.opacity.reset(1.0);
            renderer.visual_scale.reset(1.0);
            renderer.softness.reset(0.0);
            if matches!(terminal, DictationIndicatorEvent::JobCompleted { .. }) {
                renderer.handle(DictationIndicatorEvent::Submitted { job_id: 99 });
            }
            renderer.handle(terminal);
            let started = renderer.phase_started;
            renderer.last_frame = started;
            let mut alive = true;
            for frame in 0..120 {
                alive = renderer.draw_with(started + Duration::from_millis(frame * 16), |_| None);
            }
            assert!(
                !alive,
                "finished HUD must stop even when WindowServer supplies no drawable"
            );
            assert!(renderer.jobs.is_empty());
            assert!(renderer.capture_phase.is_none());
        }
    }

    #[test]
    fn viewport_updates_do_not_block_space_recovery_behind_the_renderer() {
        let shared = Arc::new(SharedRenderer::new().expect("local macOS checks require Metal"));
        let guard = shared.renderer.lock().unwrap();
        let worker_shared = shared.clone();
        let (sent, received) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            worker_shared.set_viewport(1.0, 1.5);
            sent.send(()).unwrap();
        });
        let completed_without_renderer = received.recv_timeout(Duration::from_secs(1));
        drop(guard);
        worker.join().unwrap();
        assert!(
            completed_without_renderer.is_ok(),
            "UI recovery must not wait for the GPU"
        );
        shared.set_viewport(1.0, 1.5);
        let renderer = shared.renderer.lock().unwrap();
        assert_eq!(renderer.scale, 1.0);
        assert_eq!(renderer.size_factor, 1.5);
    }

    #[test]
    fn quiet_and_silent_jobs_end_with_a_written_notice_instead_of_a_check() {
        let mut renderer = MetalRenderer::new().expect("local macOS checks require Metal");
        renderer.handle(DictationIndicatorEvent::Started);
        renderer.handle(DictationIndicatorEvent::Submitted { job_id: 1 });
        renderer.handle(DictationIndicatorEvent::JobQuiet { job_id: 1 });
        renderer.handle(DictationIndicatorEvent::JobCompleted { job_id: 1 });
        assert_eq!(renderer.phase, Phase::Notice);
        assert_eq!(renderer.notice, Some(HudNotice::LowAudio));
        assert!(renderer.quiet_jobs.is_empty());

        renderer.handle(DictationIndicatorEvent::Started);
        renderer.handle(DictationIndicatorEvent::Submitted { job_id: 2 });
        renderer.handle(DictationIndicatorEvent::JobNoAudio { job_id: 2 });
        assert_eq!(renderer.phase, Phase::Notice);
        assert_eq!(renderer.notice, Some(HudNotice::NoAudio));

        // A normal job still ends with the check.
        renderer.handle(DictationIndicatorEvent::Started);
        renderer.handle(DictationIndicatorEvent::Submitted { job_id: 3 });
        renderer.handle(DictationIndicatorEvent::JobCompleted { job_id: 3 });
        assert_ne!(renderer.phase, Phase::Notice);
        assert!(renderer.completion_pending);

        // A quiet mark for an unknown job is ignored.
        renderer.handle(DictationIndicatorEvent::JobQuiet { job_id: 99 });
        assert!(renderer.quiet_jobs.is_empty());
    }

    #[test]
    fn hover_stop_button_hit_test_and_renderer_state_only_activate_while_transcribing() {
        for scale in [1.0_f32, 1.5, 2.0] {
            let frame = NSRect::new(
                NSPoint::new(400.0, 700.0),
                NSSize::new(
                    f64::from(WINDOW_WIDTH * scale),
                    f64::from(WINDOW_HEIGHT * scale),
                ),
            );
            let center = NSPoint::new(
                frame.origin.x + frame.size.width / 2.0,
                frame.origin.y + frame.size.height / 2.0,
            );
            assert_eq!(pointer_in_capsule_space(frame, center, scale), (0.0, 0.0));
            let button_point = NSPoint::new(
                center.x + f64::from(CANCEL_BUTTON_CENTER_X * scale),
                center.y,
            );
            let (x, y) = pointer_in_capsule_space(frame, button_point, scale);
            assert!((x - CANCEL_BUTTON_CENTER_X).abs() < 0.01);
            assert!(y.abs() < 0.01);
            assert_eq!(hit_test_processing_pill(x, y, false), (true, true));
            // Left wave area hovers the pill without capturing the stop button.
            assert_eq!(hit_test_processing_pill(-10.0, 0.0, false), (true, false));
            // Expanded cap stays hovered through hysteresis once revealed.
            assert_eq!(hit_test_processing_pill(35.0, 0.0, false), (false, false));
            assert_eq!(hit_test_processing_pill(35.0, 0.0, true), (true, true));
            // Outside the capsule is never hovered.
            assert_eq!(hit_test_processing_pill(0.0, 20.0, true), (false, false));
            assert_eq!(
                hit_test_processing_pill(f32::NAN, 0.0, true),
                (false, false)
            );
        }

        let mut renderer = MetalRenderer::new().expect("local macOS checks require Metal");
        renderer.handle(DictationIndicatorEvent::Started);
        assert!(!renderer.can_cancel_processing());
        renderer.set_hover_state(true, true, true);
        assert!(!renderer.hovered);

        renderer.handle(DictationIndicatorEvent::Submitted { job_id: 1 });
        renderer.handle(DictationIndicatorEvent::Transcribing { job_id: 1 });
        assert!(renderer.can_cancel_processing());
        renderer.set_hover_state(true, true, false);
        let start = Instant::now();
        let mut last_uniforms = None;
        for frame in 1..=30 {
            let (uniforms, _) = renderer.step_frame(start + Duration::from_millis(frame * 16));
            last_uniforms = Some(uniforms);
        }
        let uniforms = last_uniforms.unwrap();
        assert!(uniforms.width > HOVER_CAPSULE_WIDTH - 0.5);
        assert!(uniforms.cancel_reveal > 0.95);
        assert!(uniforms.cancel_hover > 0.95);

        // Finishing or starting a new recording clears cancelability immediately.
        renderer.handle(DictationIndicatorEvent::JobCompleted { job_id: 1 });
        assert!(!renderer.can_cancel_processing());
        assert!(!renderer.hovered);
        assert!(!renderer.cancel_hovered);
    }
}

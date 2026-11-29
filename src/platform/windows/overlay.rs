//! Click-through overlays on Windows: a layered, topmost, non-activating
//! tool window that shows premultiplied BGRA pixels, and text drawn with GDI
//! as a coverage mask to composite into them. An overlay can take clicks
//! for a moment (the HUD's stop button) without ever activating.

use std::cell::Cell;

use color_eyre::eyre::{Result, eyre};
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
    BLENDFUNCTION, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
    DT_WORD_ELLIPSIS, DT_WORDBREAK, DeleteDC, DeleteObject, DrawTextW, FF_DONTCARE, GdiFlush,
    HBITMAP, HDC, HGDIOBJ, OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_EXSTYLE, GWLP_USERDATA, GetMessagePos,
    GetWindowLongPtrW, HWND_TOPMOST, IDC_HAND, IsWindowVisible, KillTimer, LoadCursorW,
    MA_NOACTIVATE, RegisterClassW, SW_HIDE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetTimer, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WM_CAPTURECHANGED, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

/// A 32-bit top-down DIB selected into its own memory DC.
struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
    width: usize,
    height: usize,
}

impl Surface {
    fn new(width: usize, height: usize) -> Option<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: A memory DC and a DIB section owned by this surface.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let mut bits = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                let _ = DeleteDC(dc);
                return None;
            };
            let previous = SelectObject(dc, HGDIOBJ::from(bitmap));
            Some(Self {
                dc,
                bitmap,
                previous,
                bits: bits.cast(),
                width,
                height,
            })
        }
    }

    fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: The section holds width × height × 4 bytes while selected.
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.width * self.height * 4) }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: Restores and frees what `new` created.
        unsafe {
            SelectObject(self.dc, self.previous);
            let _ = DeleteObject(HGDIOBJ::from(self.bitmap));
            let _ = DeleteDC(self.dc);
        }
    }
}

/// The timer that hides an overlay on its own (`Overlay::hide_after`).
const HIDE_TIMER: usize = 1;

/// The left button as the overlay saw it while it took clicks.
#[derive(Default)]
struct Input {
    pressed: Cell<bool>,
    released: Cell<Option<POINT>>,
}

fn message_point() -> POINT {
    // SAFETY: Returns the cursor screen coordinates for the last retrieved message.
    let packed = unsafe { GetMessagePos() };
    POINT {
        x: i32::from((packed & 0xFFFF) as i16),
        y: i32::from(((packed >> 16) & 0xFFFF) as i16),
    }
}

unsafe extern "system" fn overlay_window(
    window: HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    // SAFETY: The user data is the owning overlay's `Input`, cleared before
    // the overlay frees it; messages arrive on that overlay's thread.
    let input = unsafe { (GetWindowLongPtrW(window, GWLP_USERDATA) as *const Input).as_ref() };
    match (message, input) {
        // A click never takes focus from the app being dictated into.
        (WM_MOUSEACTIVATE, _) => return LRESULT(MA_NOACTIVATE as isize),
        (WM_LBUTTONDOWN, Some(input)) => {
            input.pressed.set(true);
            // SAFETY: Keeps the release even if the pointer leaves.
            unsafe { SetCapture(window) };
            return LRESULT(0);
        }
        (WM_LBUTTONUP, Some(input)) => {
            if input.pressed.replace(false) {
                input.released.set(Some(message_point()));
            }
            // SAFETY: Releases the capture taken on press.
            let _ = unsafe { ReleaseCapture() };
            return LRESULT(0);
        }
        (WM_CAPTURECHANGED, Some(input)) => input.pressed.set(false),
        (WM_TIMER, _) if wparam.0 == HIDE_TIMER => {
            // SAFETY: This window's own timer and visibility.
            unsafe {
                let _ = KillTimer(Some(window), HIDE_TIMER);
                let _ = ShowWindow(window, SW_HIDE);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: Default handling for everything else.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// A click-through overlay window and the pixels it shows.
pub struct Overlay {
    window: HWND,
    surface: Option<Surface>,
    accepts_clicks: bool,
    input: Box<Input>,
}

impl Overlay {
    /// Creates the hidden window on the calling (UI) thread.
    pub fn new(title: &str) -> Result<Self> {
        // SAFETY: The executable's own module handle.
        let instance = unsafe { GetModuleHandleW(None) }?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(overlay_window),
            hInstance: instance.into(),
            lpszClassName: w!("EnduOverlay"),
            // SAFETY: A shared system cursor (clickable only over the stop button).
            hCursor: unsafe { LoadCursorW(None, IDC_HAND) }.unwrap_or_default(),
            ..Default::default()
        };
        // SAFETY: Registering twice fails harmlessly.
        unsafe { RegisterClassW(&class) };
        let title = super::util::wide(title);
        // SAFETY: A hidden, layered, click-through popup that never activates.
        let window = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOPMOST,
                w!("EnduOverlay"),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            )
        }
        .map_err(|error| eyre!("could not create an overlay window: {error}"))?;
        let input = Box::<Input>::default();
        // SAFETY: The box outlives the window's use of it (see `Drop`).
        unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, (&raw const *input) as isize) };
        Ok(Self {
            window,
            surface: None,
            accepts_clicks: false,
            input,
        })
    }

    /// Lets the pointer's clicks land on the overlay's opaque pixels, or
    /// sends them through to the windows below again.
    pub fn set_accepts_clicks(&mut self, accepts: bool) {
        if self.accepts_clicks == accepts {
            return;
        }
        self.accepts_clicks = accepts;
        // SAFETY: Changes this window's own extended style.
        unsafe {
            let style = GetWindowLongPtrW(self.window, GWL_EXSTYLE);
            let transparent = WS_EX_TRANSPARENT.0 as isize;
            SetWindowLongPtrW(
                self.window,
                GWL_EXSTYLE,
                if accepts {
                    style & !transparent
                } else {
                    style | transparent
                },
            );
            let _ = SetWindowPos(
                self.window,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
            if !accepts && GetCapture() == self.window {
                let _ = ReleaseCapture();
            }
        }
        if !accepts {
            self.input.pressed.set(false);
            self.input.released.set(None);
        }
    }

    /// The left button is down on the overlay.
    pub fn is_pressed(&self) -> bool {
        self.input.pressed.get()
    }

    /// The screen coordinates where the left button went up after a press on
    /// the overlay, once.
    pub fn take_release(&self) -> Option<POINT> {
        self.input.released.replace(None)
    }

    /// The pixel buffer for a `width` × `height` frame, cleared.
    pub fn frame(&mut self, width: usize, height: usize) -> Option<&mut [u8]> {
        if self
            .surface
            .as_ref()
            .is_none_or(|surface| surface.width != width || surface.height != height)
        {
            self.surface = Surface::new(width.max(1), height.max(1));
        }
        let pixels = self.surface.as_mut()?.pixels();
        pixels.fill(0);
        Some(pixels)
    }

    /// Shows the last frame at `(x, y)`, the window's top-left in physical
    /// pixels, without activating it.
    pub fn present(&mut self, x: i32, y: i32) {
        let Some(surface) = &self.surface else {
            return;
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let size = SIZE {
            cx: surface.width as i32,
            cy: surface.height as i32,
        };
        // SAFETY: The surface's DC holds a premultiplied 32-bit bitmap of
        // `size`; the window is layered.
        unsafe {
            let _ = GdiFlush();
            let _ = UpdateLayeredWindow(
                self.window,
                None,
                Some(&POINT { x, y }),
                Some(&size),
                Some(surface.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            if !IsWindowVisible(self.window).as_bool() {
                let _ = SetWindowPos(
                    self.window,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    }

    pub fn hide(&mut self) {
        self.set_accepts_clicks(false);
        // SAFETY: This overlay's own timer and visibility.
        unsafe {
            let _ = KillTimer(Some(self.window), HIDE_TIMER);
            if IsWindowVisible(self.window).as_bool() {
                let _ = ShowWindow(self.window, SW_HIDE);
            }
        }
    }

    /// Hides the overlay after `delay` without anyone driving it; the UI
    /// loop can sleep meanwhile.
    pub fn hide_after(&mut self, delay: std::time::Duration) {
        let milliseconds = u32::try_from(delay.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: A timer on this overlay's window, replaced if it exists.
        unsafe { SetTimer(Some(self.window), HIDE_TIMER, milliseconds, None) };
    }

    pub fn is_shown(&self) -> bool {
        // SAFETY: Reads this window's visibility.
        unsafe { IsWindowVisible(self.window) }.as_bool()
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.surface = None;
        // SAFETY: This overlay owns its window; the window stops reading
        // `input` before it is freed.
        unsafe {
            SetWindowLongPtrW(self.window, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.window);
        }
    }
}

/// How a block of text is laid out in its box.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextLayout {
    /// One centered line.
    Line,
    /// Centered lines, broken at newlines and to fit the width.
    Wrapped,
}

/// Text coverage for a `width` × `height` box: one byte per pixel, drawn
/// with grayscale antialiasing in Segoe UI.
pub fn text_mask(
    text: &str,
    pixel_height: i32,
    weight: i32,
    layout: TextLayout,
    width: usize,
    height: usize,
) -> Vec<u8> {
    let Some(mut surface) = Surface::new(width.max(1), height.max(1)) else {
        return vec![0; width * height];
    };
    surface.pixels().fill(0);
    let mut units: Vec<u16> = text.encode_utf16().collect();
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: height as i32,
    };
    let format = match layout {
        TextLayout::Line => DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        TextLayout::Wrapped => DT_CENTER | DT_WORDBREAK | DT_WORD_ELLIPSIS | DT_NOPREFIX,
    };
    // SAFETY: A font and text drawn into this surface's DC, then released.
    unsafe {
        let font = CreateFontW(
            -pixel_height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            FF_DONTCARE.0 as u32,
            w!("Segoe UI"),
        );
        let previous = SelectObject(surface.dc, HGDIOBJ::from(font));
        SetTextColor(surface.dc, COLORREF(0x00FF_FFFF));
        SetBkMode(surface.dc, TRANSPARENT);
        DrawTextW(surface.dc, &mut units, &mut rect, format);
        let _ = GdiFlush();
        SelectObject(surface.dc, previous);
        let _ = DeleteObject(HGDIOBJ::from(font));
    }
    // White text on black: any channel is the coverage.
    surface.pixels().chunks(4).map(|pixel| pixel[1]).collect()
}

/// Composites `color` through `mask` at `opacity` over premultiplied BGRA
/// `pixels` of the same width, with the mask's top-left at `(left, top)`.
pub fn composite_mask(
    pixels: &mut [u8],
    width: usize,
    mask: &[u8],
    mask_width: usize,
    origin: (usize, usize),
    color: [f32; 3],
    opacity: f32,
) {
    let height = pixels.len() / 4 / width.max(1);
    for (index, coverage) in mask.iter().enumerate() {
        if *coverage == 0 {
            continue;
        }
        let (x, y) = (origin.0 + index % mask_width, origin.1 + index / mask_width);
        if x >= width || y >= height {
            continue;
        }
        let alpha = f32::from(*coverage) / 255.0 * opacity.clamp(0.0, 1.0);
        let offset = (y * width + x) * 4;
        let pixel = &mut pixels[offset..offset + 4];
        for (channel, value) in [color[2], color[1], color[0]].into_iter().enumerate() {
            let destination = f32::from(pixel[channel]) / 255.0;
            pixel[channel] = ((value * alpha + destination * (1.0 - alpha)) * 255.0).round() as u8;
        }
        let destination = f32::from(pixel[3]) / 255.0;
        pixel[3] = ((alpha + destination * (1.0 - alpha)) * 255.0).round() as u8;
    }
}

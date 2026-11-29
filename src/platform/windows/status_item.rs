//! The notification-area (tray) icon and its menu on Windows.
//!
//! A hidden window on the UI thread owns the icon; GPUI's message loop
//! delivers its messages. Left click opens Settings, right click the menu,
//! which is built when it opens. The icon is Endu's "e", drawn for the
//! taskbar's light or dark theme, with a colored dot while recording,
//! transcribing or holding a dictation to paste, at the taskbar's DPI and
//! redrawn when the scale or theme changes. It does not animate, so it never
//! asks for frames.

use std::cell::RefCell;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

use color_eyre::eyre::{Result, eyre};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_BITFIELDS, BITMAPV5HEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
    HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, EVENT_SYSTEM_FOREGROUND, FindWindowW, GetClassNameW, GetCursorPos,
    GetForegroundWindow, GetWindowThreadProcessId, HICON, HMENU, ICONINFO, MENU_ITEM_FLAGS,
    MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, PostMessageW, RegisterClassW,
    RegisterWindowMessageW, SM_CXSMICON, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenuEx, WINDOW_EX_STYLE, WINDOW_STYLE, WINEVENT_OUTOFCONTEXT,
    WM_APP, WM_CONTEXTMENU, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_NULL, WM_SETTINGCHANGE, WNDCLASSW,
};
use windows::core::{BOOL, HSTRING, PCWSTR, w};

use super::util;
use crate::dictation_indicator::DictationIndicatorEvent;
use crate::i18n::t;
use crate::status_item::{
    IconActivity, IconPhase, StatusItemAction, recent_failures, recent_menu_label,
    recovery_menu_label, status_headline,
};

const ICON_ID: u32 = 1;
/// `NIN_SELECT | NINF_KEY`: the icon chosen with the keyboard.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const CALLBACK_MESSAGE: u32 = WM_APP + 1;

struct Tray {
    window: HWND,
    actions: SyncSender<StatusItemAction>,
    activity: IconActivity,
    phase: IconPhase,
    ready_to_paste: bool,
    update_version: Option<String>,
    history: Option<crate::history::History>,
    recovery: Option<crate::recording_recovery::RecordingRecovery>,
    icon: HICON,
    /// The size and taskbar theme `icon` was drawn for.
    drawn_for: (usize, bool),
    /// Explorer broadcasts this when the taskbar is recreated.
    taskbar_created: u32,
    /// Tracks the last non-shell foreground window for Paste Last.
    foreground_hook: HWINEVENTHOOK,
}

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

fn notify_data(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: ICON_ID,
        ..Default::default()
    }
}

fn set_tip(data: &mut NOTIFYICONDATAW, text: &str) {
    let units: Vec<u16> = text.encode_utf16().take(data.szTip.len() - 1).collect();
    data.szTip[..units.len()].copy_from_slice(&units);
    data.szTip[units.len()] = 0;
}

/// Adds the icon (again, after Explorer restarts).
fn add_icon(tray: &Tray) -> bool {
    let mut data = notify_data(tray.window);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = CALLBACK_MESSAGE;
    data.hIcon = tray.icon;
    set_tip(&mut data, tray.phase.label());
    // SAFETY: `data` is a valid notify structure for this window.
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool();
    data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    // SAFETY: As above.
    let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) };
    added
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Badge {
    None,
    Recording,
    Processing,
    Ready,
    Update,
}

fn badge(phase: IconPhase, ready_to_paste: bool, update: bool) -> Badge {
    match phase {
        IconPhase::Recording => Badge::Recording,
        IconPhase::Processing => Badge::Processing,
        IconPhase::Idle if ready_to_paste => Badge::Ready,
        IconPhase::Idle if update => Badge::Update,
        IconPhase::Idle => Badge::None,
    }
}

fn dark_taskbar() -> bool {
    util::user_dword(
        r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        "SystemUsesLightTheme",
    ) != Some(1)
}

fn refresh_icon(tray: &mut Tray) {
    let size = icon_size();
    let dark_taskbar = dark_taskbar();
    let pixels = glyph::render(
        size,
        dark_taskbar,
        badge(
            tray.phase,
            tray.ready_to_paste,
            tray.update_version.is_some(),
        ),
    );
    let Some(icon) = create_icon(size, &pixels) else {
        return;
    };
    let mut data = notify_data(tray.window);
    data.uFlags = NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.hIcon = icon;
    set_tip(&mut data, tray.phase.label());
    // SAFETY: `data` is a valid notify structure for this window.
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    if !tray.icon.is_invalid() {
        // SAFETY: The previous icon is no longer shown.
        let _ = unsafe { DestroyIcon(tray.icon) };
    }
    tray.icon = icon;
    tray.drawn_for = (size, dark_taskbar);
}

/// The small-icon size at the taskbar's DPI, which follows its monitor's
/// scale even when it changed after Endu started.
fn icon_size() -> usize {
    // SAFETY: Window lookups and metric queries without side effects.
    let size = unsafe {
        let taskbar = FindWindowW(w!("Shell_TrayWnd"), None).unwrap_or_default();
        let dpi = if taskbar.is_invalid() {
            0
        } else {
            GetDpiForWindow(taskbar)
        };
        let dpi = if dpi == 0 { GetDpiForSystem() } else { dpi };
        GetSystemMetricsForDpi(SM_CXSMICON, dpi)
    };
    usize::try_from(size)
        .ok()
        .filter(|size| (16..=64).contains(size))
        .unwrap_or(16)
}

/// An icon from straight-alpha BGRA rows, top row first.
fn create_icon(size: usize, bgra: &[u8]) -> Option<HICON> {
    let header = BITMAPV5HEADER {
        bV5Size: size_of::<BITMAPV5HEADER>() as u32,
        bV5Width: size as i32,
        // Negative: top-down rows.
        bV5Height: -(size as i32),
        bV5Planes: 1,
        bV5BitCount: 32,
        bV5Compression: BI_BITFIELDS,
        bV5RedMask: 0x00FF_0000,
        bV5GreenMask: 0x0000_FF00,
        bV5BlueMask: 0x0000_00FF,
        bV5AlphaMask: 0xFF00_0000,
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    // SAFETY: A 32-bit top-down DIB of `size` × `size`; `bits` receives its
    // pixel memory, filled below.
    let color = unsafe {
        CreateDIBSection(
            None,
            (&raw const header).cast(),
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )
    }
    .ok()?;
    // SAFETY: The section holds size × size × 4 bytes.
    unsafe { std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), size * size * 4) };
    // A cleared monochrome mask with word-aligned rows; ignored where the
    // color bitmap has alpha.
    let mask_bits = vec![0u8; size.div_ceil(16) * 2 * size];
    // SAFETY: `mask_bits` holds every row of a 1-bit `size` × `size` bitmap.
    let mask = unsafe {
        CreateBitmap(
            size as i32,
            size as i32,
            1,
            1,
            Some(mask_bits.as_ptr().cast()),
        )
    };
    let info = ICONINFO {
        fIcon: BOOL::from(true),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    // SAFETY: Both bitmaps are valid; the icon copies them.
    let icon = unsafe { CreateIconIndirect(&info) }.ok();
    for bitmap in [color, mask] {
        // SAFETY: The icon holds its own copies.
        let _ = unsafe { DeleteObject(HGDIOBJ::from(bitmap)) };
    }
    icon
}

/// Endu's single-stroke "e" on a 24-point design square, as the macOS menu
/// bar draws it, rasterized with distance-based antialiasing.
mod glyph {
    use super::Badge;

    const WAVE_X: [f64; 8] = [4.5, 6.0, 8.0, 10.5, 13.0, 15.0, 16.5, 20.0];
    const WAVE_Y: [f64; 8] = [0.0, 0.0, -3.5, 3.5, -3.0, 1.5, 0.0, 0.0];
    const CENTER: f64 = 12.0;
    const RADIUS: f64 = 8.0;
    /// The arc leaves the crossbar's right end and stops 45° short of it.
    const GAP_DEGREES: f64 = 45.0;
    const STROKE: f64 = 2.3;
    const BADGE_CENTER: (f64, f64) = (19.5, 4.5);
    const BADGE_RADIUS: f64 = 4.0;
    const BADGE_GAP: f64 = 1.4;

    fn segment_distance(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let length = dx * dx + dy * dy;
        let t = if length == 0.0 {
            0.0
        } else {
            (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / length).clamp(0.0, 1.0)
        };
        (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
    }

    fn arc_distance(p: (f64, f64)) -> f64 {
        let (dx, dy) = (p.0 - CENTER, p.1 - CENTER);
        // Rows grow downward, so positive angles turn clockwise on screen.
        let angle = dy.atan2(dx).to_degrees().rem_euclid(360.0);
        if angle > 0.0 && angle < GAP_DEGREES {
            let end = |degrees: f64| {
                let radians = degrees.to_radians();
                (
                    CENTER + RADIUS * radians.cos(),
                    CENTER + RADIUS * radians.sin(),
                )
            };
            let (a, b) = (end(0.0), end(GAP_DEGREES));
            (p.0 - a.0)
                .hypot(p.1 - a.1)
                .min((p.0 - b.0).hypot(p.1 - b.1))
        } else {
            (dx.hypot(dy) - RADIUS).abs()
        }
    }

    pub(super) fn stroke_distance(p: (f64, f64)) -> f64 {
        let wave = WAVE_X
            .iter()
            .zip(WAVE_Y)
            .map(|(x, y)| (*x, CENTER + y))
            .collect::<Vec<_>>();
        wave.windows(2)
            .map(|pair| segment_distance(p, pair[0], pair[1]))
            .fold(arc_distance(p), f64::min)
    }

    fn coverage(distance: f64, half_width: f64, unit: f64) -> f64 {
        ((half_width - distance) / unit + 0.5).clamp(0.0, 1.0)
    }

    fn badge_color(badge: Badge, ink: [u8; 3]) -> Option<[u8; 3]> {
        match badge {
            Badge::None => None,
            Badge::Recording => Some([0x4D, 0x48, 0xE5]),
            Badge::Processing => Some([0x00, 0xA5, 0xF5]),
            Badge::Ready => Some([0xF2, 0x8C, 0x2F]),
            Badge::Update => Some(ink),
        }
    }

    /// Straight-alpha BGRA pixels, `size` × `size`, top row first.
    pub(super) fn render(size: usize, dark_taskbar: bool, badge: Badge) -> Vec<u8> {
        let ink = if dark_taskbar {
            [0xFF, 0xFF, 0xFF]
        } else {
            [0x1C, 0x1C, 0x1C]
        };
        let unit = 24.0 / size as f64;
        let dot = badge_color(badge, ink);
        let mut pixels = vec![0u8; size * size * 4];
        for row in 0..size {
            for column in 0..size {
                let p = ((column as f64 + 0.5) * unit, (row as f64 + 0.5) * unit);
                let mut alpha = coverage(stroke_distance(p), STROKE / 2.0, unit);
                let mut color = ink;
                if let Some(dot_color) = dot {
                    let from_badge = (p.0 - BADGE_CENTER.0).hypot(p.1 - BADGE_CENTER.1);
                    // Clear a ring so the dot never touches the stroke.
                    alpha *= 1.0 - coverage(from_badge, BADGE_RADIUS + BADGE_GAP, unit);
                    let dot_alpha = coverage(from_badge, BADGE_RADIUS, unit);
                    if dot_alpha > 0.0 {
                        let total = dot_alpha + alpha * (1.0 - dot_alpha);
                        for channel in 0..3 {
                            color[channel] = ((f64::from(dot_color[channel]) * dot_alpha
                                + f64::from(ink[channel]) * alpha * (1.0 - dot_alpha))
                                / total.max(f64::EPSILON))
                            .round() as u8;
                        }
                        alpha = total;
                    }
                }
                let offset = (row * size + column) * 4;
                pixels[offset..offset + 3].copy_from_slice(&color);
                pixels[offset + 3] = (alpha * 255.0).round() as u8;
            }
        }
        pixels
    }
}

unsafe extern "system" fn tray_window(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == CALLBACK_MESSAGE {
        // NOTIFYICON_VERSION_4: the event is the low word of lParam and the
        // anchor point is wParam.
        let event = (lparam.0 as u32) & 0xFFFF;
        match event {
            NIN_SELECT | NIN_KEYSELECT => send(StatusItemAction::OpenSettings),
            WM_CONTEXTMENU => {
                let anchor = POINT {
                    x: i32::from((wparam.0 & 0xFFFF) as i16),
                    y: i32::from(((wparam.0 >> 16) & 0xFFFF) as i16),
                };
                show_menu(window, (anchor.x != 0 || anchor.y != 0).then_some(anchor));
            }
            _ => {}
        }
        return LRESULT(0);
    }
    if matches!(message, WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE) {
        // A scale or theme change: redraw only if the icon would differ.
        TRAY.with(|tray| {
            if let Ok(mut tray) = tray.try_borrow_mut()
                && let Some(tray) = tray.as_mut()
                && tray.drawn_for != (icon_size(), dark_taskbar())
            {
                refresh_icon(tray);
            }
        });
    }
    let recreated = TRAY.with(|tray| {
        tray.try_borrow()
            .ok()
            .as_deref()
            .and_then(Option::as_ref)
            .is_some_and(|tray| tray.taskbar_created != 0 && message == tray.taskbar_created)
    });
    if recreated {
        TRAY.with(|tray| {
            if let Ok(mut tray) = tray.try_borrow_mut()
                && let Some(tray) = tray.as_mut()
            {
                add_icon(tray);
                // A new taskbar may sit at another scale or theme.
                if tray.drawn_for != (icon_size(), dark_taskbar()) {
                    refresh_icon(tray);
                }
            }
        });
        return LRESULT(0);
    }
    // SAFETY: Default handling for every other message.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// Queues a menu action and wakes the UI loop, which sleeps while idle.
fn send(action: StatusItemAction) {
    let sent = TRAY.with(|tray| {
        tray.try_borrow()
            .ok()
            .as_deref()
            .and_then(Option::as_ref)
            .is_some_and(|tray| tray.actions.try_send(action).is_ok())
    });
    if sent {
        crate::desktop::wake_ui();
    }
}

pub fn install() -> Result<Receiver<StatusItemAction>> {
    if !super::app::on_main_thread() {
        return Err(eyre!("the tray icon requires the UI thread"));
    }
    // SAFETY: The executable's own module handle.
    let instance = unsafe { GetModuleHandleW(None) }?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(tray_window),
        hInstance: instance.into(),
        lpszClassName: w!("EnduTrayWindow"),
        ..Default::default()
    };
    // SAFETY: A valid class; registering twice fails harmlessly.
    unsafe { RegisterClassW(&class) };
    // SAFETY: A hidden top-level window that only receives tray messages.
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EnduTrayWindow"),
            w!("Endu"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }?;
    // SAFETY: Registers (or looks up) Explorer's broadcast message.
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    let (actions, receiver) = sync_channel(16);
    let size = icon_size();
    let dark = dark_taskbar();
    let Some(icon) = create_icon(size, &glyph::render(size, dark, Badge::None)) else {
        // SAFETY: Destroys the window created above before returning the error.
        let _ = unsafe { DestroyWindow(window) };
        return Err(eyre!("could not draw the tray icon"));
    };
    let foreground_hook = watch_foreground();
    let tray = Tray {
        window,
        actions,
        activity: IconActivity::default(),
        phase: IconPhase::Idle,
        ready_to_paste: false,
        update_version: None,
        history: None,
        recovery: None,
        icon,
        drawn_for: (size, dark),
        taskbar_created,
        foreground_hook,
    };
    // Started at sign-in, the taskbar may not exist yet; the icon is added
    // again when Explorer announces it.
    if !add_icon(&tray) {
        tracing::warn!("the taskbar refused the tray icon; waiting for it to start");
    }
    TRAY.with(|slot| *slot.borrow_mut() = Some(tray));
    Ok(receiver)
}

pub fn set_stores(
    history: Option<crate::history::History>,
    recovery: Option<crate::recording_recovery::RecordingRecovery>,
) {
    TRAY.with(|tray| {
        if let Some(tray) = tray.borrow_mut().as_mut() {
            tray.history = history;
            tray.recovery = recovery;
        }
    });
}

pub fn installed() -> bool {
    TRAY.with(|tray| tray.borrow().is_some())
}

fn update(change: impl FnOnce(&mut Tray)) {
    TRAY.with(|tray| {
        // Windows can deliver the tray's own messages while an update calls
        // into the shell; those never wait on this one.
        let Ok(mut tray) = tray.try_borrow_mut() else {
            return;
        };
        if let Some(tray) = tray.as_mut() {
            let before = (
                tray.phase,
                tray.ready_to_paste,
                tray.update_version.is_some(),
            );
            change(tray);
            tray.phase = tray.activity.phase();
            if before
                != (
                    tray.phase,
                    tray.ready_to_paste,
                    tray.update_version.is_some(),
                )
            {
                refresh_icon(tray);
            }
        }
    });
}

pub fn handle_indicator(event: DictationIndicatorEvent) {
    if matches!(event, DictationIndicatorEvent::Meter { .. }) {
        return;
    }
    update(|tray| tray.activity.apply(event));
}

/// The tray icon does not animate.
pub fn animate() {}

pub fn is_animating() -> bool {
    false
}

pub fn set_ready_to_paste(ready: bool) {
    update(|tray| tray.ready_to_paste = ready);
}

pub fn set_pending_update(version: Option<String>) {
    update(|tray| tray.update_version = version);
}

/// One menu being built: its handle and the action behind each id.
struct MenuBuilder {
    actions: Vec<StatusItemAction>,
}

impl MenuBuilder {
    fn item(&mut self, menu: HMENU, title: &str, action: StatusItemAction, checked: bool) {
        self.actions.push(action);
        let flags = if checked {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        append(menu, flags, self.actions.len(), title);
    }
}

fn append(menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, title: &str) {
    // `&` starts a mnemonic in menu text.
    let title = HSTRING::from(title.replace('&', "&&"));
    // SAFETY: A valid menu and string.
    let _ = unsafe { AppendMenuW(menu, flags, id, &title) };
}

fn separator(menu: HMENU) {
    // SAFETY: A valid menu.
    let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };
}

fn submenu() -> Option<HMENU> {
    // SAFETY: Destroyed with its parent.
    unsafe { CreatePopupMenu() }.ok()
}

fn attach(menu: HMENU, child: HMENU, title: &str) {
    append(menu, MF_STRING | MF_POPUP, child.0 as usize, title);
}

/// The rows the macOS menu offers, read now.
fn build_menu(builder: &mut MenuBuilder) -> Option<HMENU> {
    let (phase, ready_to_paste, update_version, history, recovery) = TRAY.with(|tray| {
        let tray = tray.try_borrow().ok()?;
        let tray = tray.as_ref()?;
        Some((
            tray.phase,
            tray.ready_to_paste,
            tray.update_version.clone(),
            tray.history.clone(),
            tray.recovery.clone(),
        ))
    })?;
    let menu = submenu()?;
    let permissions_missing =
        !crate::onboarding::permission_warnings(crate::onboarding::status_with_api_key(true))
            .is_empty();
    let dictation = crate::app_settings::dictation_binding()
        .filter(|binding| !binding.is_empty())
        .map(|binding| binding.keycaps().join("+"));
    let headline = status_headline(
        phase,
        ready_to_paste,
        permissions_missing,
        crate::app_settings::dictation_mode(),
        dictation.as_deref(),
    );
    append(menu, MF_STRING | MF_GRAYED, 0, &headline);
    if permissions_missing {
        builder.item(
            menu,
            t("Grant Permissions…"),
            StatusItemAction::OpenSettings,
            false,
        );
    }
    let failures = recovery.as_ref().map_or_else(Vec::new, |store| {
        recent_failures(&store.entries(""), crate::history::now_ms())
    });
    if let Some(first) = failures.first() {
        builder.item(
            menu,
            &recovery_menu_label(failures.len()),
            StatusItemAction::OpenRecovery(first.clone()),
            false,
        );
    }
    separator(menu);
    builder.item(
        menu,
        if ready_to_paste {
            t("Paste Last Dictation (ready)")
        } else {
            t("Paste Last Dictation")
        },
        StatusItemAction::PasteLast,
        false,
    );
    let recent: Vec<_> = history
        .as_ref()
        .map(|history| history.search("").into_iter().take(5).collect())
        .unwrap_or_default();
    if !recent.is_empty()
        && let Some(recent_menu) = submenu()
    {
        for entry in recent {
            builder.item(
                recent_menu,
                &recent_menu_label(&entry.text, entry.application.as_deref()),
                StatusItemAction::CopyRecentHistory(entry.id),
                false,
            );
        }
        attach(menu, recent_menu, t("Recent Dictations"));
    }
    separator(menu);
    if let Some(languages) = submenu() {
        let active = crate::openrouter::load_config()
            .ok()
            .map(|config| {
                config.transcription.models.first().map_or_else(
                    || config.transcription.language.clone(),
                    |primary| crate::providers::options(&config, primary).language,
                )
            })
            .unwrap_or_else(|| crate::openrouter::AUTO_LANGUAGE.to_owned());
        for (code, label) in crate::openrouter::LANGUAGES {
            builder.item(
                languages,
                t(label),
                StatusItemAction::SetLanguage((*code).to_owned()),
                *code == active,
            );
        }
        attach(menu, languages, t("Language"));
    }
    if let Some(microphones) = submenu() {
        let saved = crate::app_settings::AppSettings::load()
            .ok()
            .and_then(|settings| settings.microphone);
        builder.item(
            microphones,
            t("Automatic"),
            StatusItemAction::SetMicrophone(None),
            saved.is_none(),
        );
        let names = crate::audio::input_device_names().unwrap_or_default();
        if !names.is_empty() {
            separator(microphones);
        }
        for name in names {
            let checked = saved.as_deref() == Some(name.as_str());
            builder.item(
                microphones,
                &name,
                StatusItemAction::SetMicrophone(Some(name.clone())),
                checked,
            );
        }
        attach(menu, microphones, t("Microphone"));
    }
    separator(menu);
    builder.item(menu, t("History"), StatusItemAction::OpenHistory, false);
    builder.item(
        menu,
        t("Statistics"),
        StatusItemAction::OpenStatistics,
        false,
    );
    if let Some(settings) = submenu() {
        for (title, action) in [
            ("General", StatusItemAction::OpenSettings),
            ("Microphone", StatusItemAction::OpenMicrophone),
            ("Providers", StatusItemAction::OpenProviders),
            ("Models", StatusItemAction::OpenModels),
            ("Post-processing", StatusItemAction::OpenPostProcessing),
            ("HUD", StatusItemAction::OpenHud),
        ] {
            builder.item(settings, t(title), action, false);
        }
        attach(menu, settings, t("Settings"));
    }
    separator(menu);
    if let Some(version) = update_version {
        builder.item(
            menu,
            &crate::tf!("Restart to Update to Endu {version}", version = version),
            StatusItemAction::RestartToUpdate,
            false,
        );
    }
    builder.item(menu, t("Quit Endu"), StatusItemAction::Quit, false);
    Some(menu)
}

/// The last window in front that was neither Endu nor the taskbar: clicking
/// the tray icon puts the taskbar in front, so this is the app the user was
/// in, which gets the focus back before a menu action runs.
static LAST_APP_WINDOW: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

fn is_shell_or_endu(window: HWND) -> bool {
    let mut pid = 0;
    // SAFETY: Reads the owning process.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if pid == std::process::id() {
        return true;
    }
    let mut class = [0u16; 64];
    // SAFETY: `class` holds 64 UTF-16 units.
    let length = unsafe { GetClassNameW(window, &mut class) };
    let class = String::from_utf16_lossy(&class[..length.max(0) as usize]);
    matches!(
        class.as_str(),
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "Progman"
            | "WorkerW"
    )
}

unsafe extern "system" fn foreground_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    window: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    if !window.is_invalid() && !is_shell_or_endu(window) {
        LAST_APP_WINDOW.store(window.0 as isize, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Follows the foreground window from the UI thread, whose loop delivers
/// out-of-context WinEvents.
fn watch_foreground() -> HWINEVENTHOOK {
    // SAFETY: Reads the current foreground window.
    let current = unsafe { GetForegroundWindow() };
    if !current.is_invalid() && !is_shell_or_endu(current) {
        LAST_APP_WINDOW.store(current.0 as isize, std::sync::atomic::Ordering::Relaxed);
    }
    // SAFETY: An out-of-context hook released in `Tray::drop`.
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(foreground_changed),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    };
    if hook.is_invalid() {
        tracing::warn!("could not follow the foreground window for the tray menu");
    }
    hook
}

fn restores_previous_foreground(action: Option<&StatusItemAction>) -> bool {
    matches!(
        action,
        None | Some(
            StatusItemAction::PasteLast
                | StatusItemAction::SetLanguage(_)
                | StatusItemAction::SetMicrophone(_)
                | StatusItemAction::CopyRecentHistory(_)
        )
    )
}

fn show_menu(window: HWND, anchor: Option<POINT>) {
    // The app the user was in gets the focus back when the menu is dismissed
    // or runs a non-window action (such as Paste Last), while window-opening
    // actions keep Endu's foreground privilege so Settings comes to the front.
    // SAFETY: Reads the foreground window.
    let front = unsafe { GetForegroundWindow() };
    let previous = if !front.is_invalid() && !is_shell_or_endu(front) {
        front
    } else {
        HWND(LAST_APP_WINDOW.load(std::sync::atomic::Ordering::Relaxed) as *mut _)
    };
    let mut builder = MenuBuilder {
        actions: Vec::new(),
    };
    let Some(menu) = build_menu(&mut builder) else {
        return;
    };
    let point = anchor.unwrap_or_else(|| {
        let mut cursor = POINT::default();
        // SAFETY: Writes the cursor position.
        let _ = unsafe { GetCursorPos(&mut cursor) };
        cursor
    });
    // SAFETY: The documented sequence for a notification-area menu: own the
    // foreground while it is open, then post a null message so it closes
    // when the user clicks elsewhere.
    let chosen = unsafe {
        let _ = SetForegroundWindow(window);
        let chosen = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY).0,
            point.x,
            point.y,
            window,
            None,
        );
        let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        chosen.0 as usize
    };
    let action = chosen
        .checked_sub(1)
        .and_then(|index| builder.actions.get(index));
    if restores_previous_foreground(action) && !previous.is_invalid() && previous != window {
        // SAFETY: Endu owns the foreground now, so it may hand it back.
        let _ = unsafe { SetForegroundWindow(previous) };
    }
    if let Some(action) = action {
        send(action.clone());
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        let data = notify_data(self.window);
        // SAFETY: Removes this window's icon, unhooks the foreground watcher
        // and frees the drawn icon and hidden message window.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            if !self.foreground_hook.is_invalid() {
                let _ = UnhookWinEvent(self.foreground_hook);
            }
            if !self.icon.is_invalid() {
                let _ = DestroyIcon(self.icon);
            }
            if !self.window.is_invalid() {
                let _ = DestroyWindow(self.window);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_glyph_is_drawn_and_the_badge_clears_its_ring() {
        let plain = glyph::render(32, true, Badge::None);
        let alpha = |pixels: &[u8]| {
            pixels
                .chunks(4)
                .map(|pixel| u32::from(pixel[3]))
                .sum::<u32>()
        };
        assert!(alpha(&plain) > 32 * 32 * 255 / 20, "the e is visible");
        let recording = glyph::render(32, true, Badge::Recording);
        assert_ne!(plain, recording);
        assert!(glyph::stroke_distance((20.0, 12.0)) < 0.01);
        assert!(glyph::stroke_distance((12.0, 4.0)) < 0.01);
    }

    #[test]
    fn badges_follow_activity_first() {
        assert_eq!(badge(IconPhase::Recording, true, true), Badge::Recording);
        assert_eq!(badge(IconPhase::Processing, true, false), Badge::Processing);
        assert_eq!(badge(IconPhase::Idle, true, true), Badge::Ready);
        assert_eq!(badge(IconPhase::Idle, false, true), Badge::Update);
        assert_eq!(badge(IconPhase::Idle, false, false), Badge::None);
    }
}

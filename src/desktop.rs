//! The GPUI application: the menu bar item, the app window, the dictation
//! HUD, and the listener thread they share a lifetime with.

use crate::i18n::t;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use color_eyre::eyre::{Result, eyre};
use gpui::{App, KeyBinding, Menu, MenuItem, SystemMenuType, WindowHandle};

use crate::app_settings::AppSettings;
use crate::app_window::{AppWindow, AppWindowPreview};
use crate::dictation_indicator::{self, DictationIndicatorEvent, DictationIndicatorUi};
use crate::doorbell::Doorbell;
use crate::listener::{ListenerControl, ListenerControls};
use crate::status_item::StatusItemAction;

pub struct ListenerConfig {
    pub event_path: PathBuf,
    pub device: Option<String>,
    pub autostart: bool,
}

static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Wakes the UI loop when it sleeps with nothing to animate.
static UI_WAKE: Doorbell = Doorbell::new();

/// While the HUD, notice or menu bar glyph animates, the UI loop turns at
/// display rate.
const ACTIVE_UI_TURN: Duration = Duration::from_millis(16);

/// At rest, the UI loop sleeps until an indicator event, a menu action, a
/// quit request, Ctrl-C, or the once-a-minute update check.
const IDLE_UI_TURN: Duration = UPDATE_CHECK_INTERVAL;

/// Asks the desktop loop to quit on its next tick. Safe from any thread;
/// used by the update relaunch so the new executable starts after this one.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn request_quit() {
    QUIT_REQUESTED.store(true, Ordering::Relaxed);
    wake_ui();
}

/// Wakes the UI loop after queueing work for it. Safe from any thread.
pub fn wake_ui() {
    UI_WAKE.ring();
}

/// What the desktop process hosts for its lifetime.
pub enum Launch {
    /// The production app.
    App(ListenerConfig),
    /// The dictation HUD driven by a synthetic capture loop.
    DictationHudPreview(crate::hud_settings::HudPreferences),
    PasteNoticePreview,
    /// One isolated, deterministic window without app services.
    Shell(AppWindowPreview),
}

type AppWindowSlot = Rc<RefCell<Option<WindowHandle<AppWindow>>>>;

struct Ui {
    app_window: AppWindowSlot,
    listener_start: Option<SyncSender<()>>,
    history: Option<crate::history::History>,
    listener_controls: ListenerControls,
    status_actions: Option<Receiver<StatusItemAction>>,
    preview: Option<AppWindowPreview>,
}

impl Ui {
    fn open(&self, cx: &mut App) -> gpui::Result<WindowHandle<AppWindow>> {
        match self.preview.clone() {
            Some(preview) => crate::app_window::open_preview(&self.app_window, preview, cx),
            None => crate::app_window::open_or_focus(
                &self.app_window,
                self.listener_start.clone(),
                self.history.clone(),
                cx,
            ),
        }
    }

    fn open_pane(
        &self,
        cx: &mut App,
        show: impl FnOnce(&mut AppWindow, &mut gpui::Context<AppWindow>),
    ) {
        match self.open(cx) {
            Ok(handle) => {
                let _ = handle.update(cx, |view, window, cx| {
                    show(view, cx);
                    view.focus_pane(window, cx);
                });
            }
            Err(error) => tracing::error!(%error, "could not open Endu"),
        }
    }
}

fn should_open_app_on_launch(
    show_dock_icon: bool,
    setup_ready: bool,
    onboarding_completed: bool,
    status_item_available: bool,
    autostart: bool,
) -> bool {
    if autostart {
        return !setup_ready || !onboarding_completed;
    }
    show_dock_icon || !setup_ready || !onboarding_completed || !status_item_available
}

pub fn run(shutdown: &'static AtomicBool, launch: Launch) -> Result<()> {
    if !crate::platform::app::on_main_thread() {
        return Err(eyre!("desktop startup requires the main thread"));
    }
    let notice_preview = matches!(&launch, Launch::PasteNoticePreview);
    let (listener, hud_preview, preview) = match launch {
        Launch::App(listener) => (Some(listener), false, None),
        Launch::DictationHudPreview(preferences) => {
            preferences.apply_runtime();
            (None, true, None)
        }
        Launch::PasteNoticePreview => (None, true, None),
        Launch::Shell(preview) => (None, false, Some(preview)),
    };
    shutdown.store(false, Ordering::Relaxed);
    // Observing first means a source change during startup still rebuilds
    // the snapshot.
    crate::platform::keyboard::observe_layout_changes();
    crate::platform::keyboard::initialize_layout()?;
    if listener.is_some() {
        // Lid changes re-resolve the microphone; previews never observe it.
        crate::clamshell::watch();
    }
    let settings = if listener.is_some() {
        // A broken settings file never blocks launch; the window shows why
        // and refuses to save defaults over it.
        AppSettings::load_for_launch().0
    } else {
        AppSettings::default()
    };
    if listener.is_some()
        && settings.vocabulary.remote_hints
        && !settings.vocabulary.terms.is_empty()
    {
        crate::openrouter::vocabulary_support::schedule(false);
    }
    let show_dock_icon = settings.show_dock_icon;
    let autostart = listener.as_ref().is_some_and(|l| l.autostart);
    #[cfg(target_os = "linux")]
    crate::platform::update_check::set_launched_autostart(autostart);
    // Previews keep their own override, applied when their window opens.
    let appearance = listener.is_some().then_some(settings.appearance);
    let setup_ready = listener.is_none() || crate::onboarding::status().ready();
    let onboarding_completed = listener.is_none() || crate::onboarding::completion_recorded();
    let history = listener.as_ref().and_then(|_| {
        crate::history::History::open_default(settings.history_retention)
            .inspect_err(|error| tracing::warn!(%error, "dictation history is unavailable"))
            .ok()
    });
    let recovery = listener
        .as_ref()
        .map(|_| {
            crate::recording_recovery::RecordingRecovery::open_default(settings.history_retention)
        })
        .transpose()?;
    let (indicator_sender, indicator_receiver) = dictation_indicator::channel();
    let preview_cancel = Arc::new(AtomicBool::new(false));
    if notice_preview {
        let sender = indicator_sender.clone();
        thread::spawn(move || {
            while !shutdown.load(Ordering::Relaxed) {
                sender.send(DictationIndicatorEvent::ReadyToPaste {
                    copied_to_clipboard: false,
                });
                thread::sleep(Duration::from_secs(1));
            }
        });
    } else if hud_preview {
        spawn_hud_preview(indicator_sender.clone(), preview_cancel.clone());
    }
    let (control_sender, control_receiver) = crate::listener::control_channel(8);
    let shutdown_wake = control_sender.clone();
    // Bind the Linux control socket before spawning the listener so rootless
    // Wayland input monitoring always sees `server_available() == true` and
    // second-launch `show` requests work from startup.
    #[cfg(target_os = "linux")]
    let linux_app_rx = if preview.is_none() && !hud_preview {
        let (app_tx, app_rx) = mpsc::sync_channel(4);
        crate::platform::control_socket::start_server(app_tx);
        Some(app_rx)
    } else {
        None
    };
    let (listener_start, listener_worker) = match listener {
        Some(listener) => {
            let events = crate::events::EventLog::create(&listener.event_path)?;
            let (start_sender, start) = mpsc::sync_channel(1);
            let indicator = indicator_sender.clone();
            let worker_history = history.clone();
            let worker_recovery = recovery.clone().expect("production recovery store");
            let worker = thread::spawn(move || {
                if !setup_ready && !wait_for_start(&start, shutdown) {
                    return;
                }
                if let Err(error) = crate::listener::listen(
                    events,
                    listener.device.as_deref(),
                    shutdown,
                    Some(indicator.clone()),
                    worker_history,
                    Some(control_receiver),
                    worker_recovery,
                ) {
                    tracing::error!(%error, "dictation listener stopped");
                    indicator.send(DictationIndicatorEvent::Failed);
                }
            });
            (Some(start_sender), Some(worker))
        }
        None => (None, None),
    };
    let listener_worker = Rc::new(RefCell::new(listener_worker));

    // Native HUD/notice previews can also receive menu and reopen actions.
    // Keep those actions isolated from real preferences and credentials too.
    let preview = preview.or_else(|| {
        hud_preview.then_some(AppWindowPreview {
            pane: crate::app_window::PreviewPane::Settings,
            onboarding: false,
            permissions_missing: false,
            open_history_retention: false,
            appearance: crate::appearance::Appearance::System,
            language: crate::i18n::LanguagePreference::English,
        })
    });
    let app_window: AppWindowSlot = Rc::new(RefCell::new(None));
    let application = if preview.is_none() && !hud_preview {
        gpui_platform::application().with_quit_mode(gpui::QuitMode::Explicit)
    } else {
        gpui_platform::application()
    };
    {
        let app_window = app_window.clone();
        let listener_start = listener_start.clone();
        let history = history.clone();
        let preview = preview.clone();
        application.on_reopen(move |cx| {
            let result = match preview.clone() {
                Some(preview) => crate::app_window::open_preview(&app_window, preview, cx),
                None => crate::app_window::open_or_focus(
                    &app_window,
                    listener_start.clone(),
                    history.clone(),
                    cx,
                ),
            };
            if let Err(error) = result {
                tracing::error!(%error, "could not open Endu");
            }
        });
    }
    let quit_worker = listener_worker.clone();
    let quit_wake = shutdown_wake.clone();
    application.run(move |cx| {
        // After GPUI installs its application class, so menus and alerts
        // follow the Appearance setting even before the window opens.
        if let Some(appearance) = appearance {
            appearance.apply_to_application();
        }
        let menu_recovery = recovery.clone();
        if let Some(recovery) = recovery {
            cx.set_global(recovery);
        }
        // The HUD preview also shows the menu bar glyph, driven by the same
        // simulated events; its menu opens only the isolated preview window.
        let status_actions = if preview.is_none() || hud_preview {
            crate::status_item::install()
                .inspect_err(|error| tracing::error!(%error, "could not install the menu bar item"))
                .ok()
        } else {
            None
        };
        if preview.is_none() && status_actions.is_some() {
            crate::status_item::set_stores(history.clone(), menu_recovery);
        }
        let tray_installed = crate::status_item::installed();
        crate::app_settings::set_dock_icon_visible(crate::app_settings::dock_icon_visible(
            show_dock_icon,
            tray_installed,
        ));
        let ui = Rc::new(Ui {
            app_window: app_window.clone(),
            listener_start,
            history,
            listener_controls: control_sender,
            status_actions,
            preview,
        });
        install_menus(cx, &ui);
        let open_on_launch = !hud_preview
            && (ui.preview.is_some()
                || should_open_app_on_launch(
                    show_dock_icon,
                    setup_ready,
                    onboarding_completed,
                    tray_installed,
                    autostart,
                ));
        if open_on_launch && let Err(error) = ui.open(cx) {
            tracing::error!(%error, "could not open Endu");
        }
        #[cfg(target_os = "linux")]
        if let Some(app_rx) = linux_app_rx {
            let show_window = ui.app_window.clone();
            let show_listener = ui.listener_start.clone();
            let show_history = ui.history.clone();
            cx.spawn(async move |cx| {
                let mut rx = app_rx;
                loop {
                    let (cmd, next_rx) = cx
                        .background_executor()
                        .spawn(async move { (rx.recv().ok(), rx) })
                        .await;
                    rx = next_rx;
                    let Some(cmd) = cmd else {
                        break;
                    };
                    let window = show_window.clone();
                    let start = show_listener.clone();
                    let hist = show_history.clone();
                    cx.update(|cx| match cmd {
                        crate::platform::control_socket::AppCommand::Show => {
                            if let Err(error) =
                                crate::app_window::open_or_focus(&window, start, hist, cx)
                            {
                                tracing::error!(%error, "could not reopen Endu window");
                            }
                        }
                        crate::platform::control_socket::AppCommand::Quit => {
                            cx.quit();
                        }
                    });
                }
            })
            .detach();
        }
        cx.on_app_quit(move |_| {
            shutdown.store(true, Ordering::Relaxed);
            quit_wake.wake();
            join_listener(&quit_worker);
            async {}
        })
        .detach();
        let indicator_enabled = hud_preview || ui.preview.is_none();
        let on_cancel_processing: Arc<dyn Fn() + Send + Sync> = if hud_preview {
            let flag = preview_cancel.clone();
            Arc::new(move || {
                flag.store(true, Ordering::Release);
            })
        } else {
            let controls = ui.listener_controls.clone();
            Arc::new(move || {
                let _ = controls.try_send(ListenerControl::StopProcessing);
            })
        };
        cx.spawn(async move |cx| {
            drive_ui(
                indicator_receiver,
                ui,
                shutdown,
                indicator_enabled,
                on_cancel_processing,
                cx,
            )
            .await;
        })
        .detach();
    });
    shutdown.store(true, Ordering::Relaxed);
    shutdown_wake.wake();
    join_listener(&listener_worker);
    Ok(())
}

fn wait_for_start(start: &Receiver<()>, shutdown: &AtomicBool) -> bool {
    loop {
        if shutdown.load(Ordering::Relaxed) {
            return false;
        }
        match start.recv_timeout(Duration::from_millis(100)) {
            Ok(()) => return true,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
}

fn join_listener(worker: &Rc<RefCell<Option<JoinHandle<()>>>>) {
    if let Some(worker) = worker.borrow_mut().take()
        && worker.join().is_err()
    {
        tracing::error!("dictation listener panicked during shutdown");
    }
}

/// The application menus, in the current interface language. Called again
/// when the language changes; actions stay registered by `install_menus`.
pub(crate) fn set_app_menus(cx: &mut App) {
    use crate::app_window::{
        CloseWindow, HideApplication, MinimizeWindow, QuitApplication, ShowAbout, ShowHistory,
        ShowHud, ShowMicrophone, ShowModels, ShowPostProcessing, ShowProviders, ShowSettings,
        ShowStatistics, ToggleFullscreen,
    };
    use crate::text_input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
    cx.set_menus(vec![
        Menu {
            name: "Endu".into(),
            disabled: false,
            items: vec![
                MenuItem::action(t("About Endu"), ShowAbout),
                MenuItem::separator(),
                MenuItem::action(t("Settings"), ShowSettings),
                MenuItem::action(t("Microphone"), ShowMicrophone),
                MenuItem::action(t("Providers"), ShowProviders),
                MenuItem::action(t("Models"), ShowModels),
                MenuItem::action(t("Post-processing"), ShowPostProcessing),
                MenuItem::action("HUD", ShowHud),
                MenuItem::action(t("History"), ShowHistory),
                MenuItem::action(t("Statistics"), ShowStatistics),
                MenuItem::separator(),
                MenuItem::os_submenu(t("Services"), SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action(t("Hide Endu"), HideApplication),
                MenuItem::separator(),
                MenuItem::action(t("Quit Endu"), QuitApplication),
            ],
        },
        Menu {
            name: t("File").into(),
            disabled: false,
            items: vec![MenuItem::action(t("Close Window"), CloseWindow)],
        },
        // Text fields handle these through their own key context; the menu
        // makes the commands discoverable and lets macOS validate them.
        Menu {
            name: t("Edit").into(),
            disabled: false,
            items: vec![
                MenuItem::os_action(t("Undo"), Undo, gpui::OsAction::Undo),
                MenuItem::os_action(t("Redo"), Redo, gpui::OsAction::Redo),
                MenuItem::separator(),
                MenuItem::os_action(t("Cut"), Cut, gpui::OsAction::Cut),
                MenuItem::os_action(t("Copy"), Copy, gpui::OsAction::Copy),
                MenuItem::os_action(t("Paste"), Paste, gpui::OsAction::Paste),
                MenuItem::os_action(t("Select All"), SelectAll, gpui::OsAction::SelectAll),
            ],
        },
        Menu {
            name: t("Window").into(),
            disabled: false,
            items: vec![
                MenuItem::action(t("Minimize"), MinimizeWindow),
                MenuItem::action(t("Enter Full Screen"), ToggleFullscreen),
            ],
        },
    ]);
}

/// A shortcut with the platform's command modifier: Command on macOS,
/// Control elsewhere.
#[cfg(target_os = "macos")]
macro_rules! primary {
    ($key:literal) => {
        concat!("cmd-", $key)
    };
}
#[cfg(not(target_os = "macos"))]
macro_rules! primary {
    ($key:literal) => {
        concat!("ctrl-", $key)
    };
}

fn install_menus(cx: &mut App, ui: &Rc<Ui>) {
    #[cfg(target_os = "macos")]
    use crate::app_window::MinimizeWindow;
    use crate::app_window::{
        CloseWindow, HideApplication, QuitApplication, ShowAbout, ShowHistory, ShowHud,
        ShowMicrophone, ShowModels, ShowPostProcessing, ShowProviders, ShowSettings,
        ShowStatistics, ToggleFullscreen,
    };
    cx.bind_keys([
        KeyBinding::new(primary!("w"), CloseWindow, None),
        KeyBinding::new(primary!("q"), QuitApplication, None),
        KeyBinding::new(primary!(","), ShowSettings, None),
        // Numbered shortcuts follow the sidebar order.
        KeyBinding::new(primary!("1"), ShowSettings, None),
        KeyBinding::new(primary!("2"), ShowMicrophone, None),
        KeyBinding::new(primary!("3"), ShowProviders, None),
        KeyBinding::new(primary!("4"), ShowModels, None),
        KeyBinding::new(primary!("5"), ShowPostProcessing, None),
        KeyBinding::new(primary!("6"), ShowHud, None),
        KeyBinding::new(primary!("7"), ShowHistory, None),
        KeyBinding::new(primary!("8"), ShowStatistics, None),
    ]);
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-h", HideApplication, None),
        KeyBinding::new("cmd-m", MinimizeWindow, None),
        KeyBinding::new("ctrl-cmd-f", ToggleFullscreen, None),
    ]);
    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([KeyBinding::new("f11", ToggleFullscreen, None)]);
    cx.bind_keys(crate::text_input::key_bindings());
    let settings_ui = ui.clone();
    cx.on_action(move |_: &ShowSettings, cx| {
        settings_ui.open_pane(cx, |window, cx| window.show_settings(cx));
    });
    let providers_ui = ui.clone();
    cx.on_action(move |_: &ShowProviders, cx| {
        providers_ui.open_pane(cx, |window, cx| window.show_providers(cx));
    });
    let models_ui = ui.clone();
    cx.on_action(move |_: &ShowModels, cx| {
        models_ui.open_pane(cx, |window, cx| window.show_models(cx));
    });
    let microphone_ui = ui.clone();
    cx.on_action(move |_: &ShowMicrophone, cx| {
        microphone_ui.open_pane(cx, |window, cx| window.show_microphone(cx));
    });
    let post_processing_ui = ui.clone();
    cx.on_action(move |_: &ShowPostProcessing, cx| {
        post_processing_ui.open_pane(cx, |window, cx| window.show_post_processing(cx));
    });
    let hud_ui = ui.clone();
    cx.on_action(move |_: &ShowHud, cx| {
        hud_ui.open_pane(cx, |window, cx| window.show_hud(cx));
    });
    let history_ui = ui.clone();
    cx.on_action(move |_: &ShowHistory, cx| {
        history_ui.open_pane(cx, |window, cx| window.show_history(cx));
    });
    let statistics_ui = ui.clone();
    cx.on_action(move |_: &ShowStatistics, cx| {
        statistics_ui.open_pane(cx, |window, cx| window.show_statistics(cx));
    });
    let close_window = ui.app_window.clone();
    cx.on_action(move |_: &CloseWindow, cx| {
        if let Some(window) = close_window.borrow_mut().take() {
            let _ = window.update(cx, |view, window, cx| {
                view.finish_editing(cx);
                window.remove_window();
            });
        }
    });
    cx.on_action(|_: &QuitApplication, cx| cx.quit());
    cx.on_action(|_: &HideApplication, _| crate::app_settings::hide_application());
    cx.on_action(|_: &ShowAbout, _| crate::app_settings::show_about_panel());
    set_app_menus(cx);
}

async fn drive_ui(
    indicator_events: Receiver<DictationIndicatorEvent>,
    ui: Rc<Ui>,
    shutdown: &AtomicBool,
    indicator_enabled: bool,
    on_cancel_processing: Arc<dyn Fn() + Send + Sync>,
    cx: &mut gpui::AsyncApp,
) {
    let mut indicator = indicator_enabled.then(|| DictationIndicatorUi::new(on_cancel_processing));
    let mut paste_notice: Option<crate::paste_notice::PasteNotice> = None;
    // The window also checks while open; this keeps the menu bar badge and
    // restart item current for people who only use the menu bar.
    let mut update_check_at = Instant::now();
    loop {
        if shutdown.load(Ordering::Relaxed) || QUIT_REQUESTED.swap(false, Ordering::Relaxed) {
            cx.update(|cx| cx.quit());
            return;
        }
        while let Ok(event) = indicator_events.try_recv() {
            // Lifecycle events also drive the status icon when the floating HUD is absent.
            if indicator.is_none() && matches!(event, DictationIndicatorEvent::Meter { .. }) {
                continue;
            }
            cx.update(|cx| {
                crate::status_item::handle_indicator(event);
                match event {
                    DictationIndicatorEvent::JobReadyToPaste {
                        copied_to_clipboard,
                        ..
                    }
                    | DictationIndicatorEvent::ReadyToPaste {
                        copied_to_clipboard,
                    } => {
                        crate::status_item::set_ready_to_paste(true);
                        if paste_notice.is_none() {
                            paste_notice = crate::paste_notice::PasteNotice::new()
                                .inspect_err(
                                    |error| tracing::warn!(%error, "could not show paste notice"),
                                )
                                .ok();
                        }
                        if let Some(notice) = &mut paste_notice {
                            notice.show(copied_to_clipboard);
                        }
                    }
                    DictationIndicatorEvent::PasteCommitted => {
                        crate::status_item::set_ready_to_paste(false);
                        if let Some(notice) = &mut paste_notice {
                            notice.hide();
                        }
                    }
                    DictationIndicatorEvent::Preparing | DictationIndicatorEvent::Started => {
                        crate::recording_recovery::stop_active_playback();
                        if let Some(notice) = &mut paste_notice {
                            notice.hide();
                        }
                    }
                    _ => {}
                }
                if let Some(indicator) = &mut indicator {
                    indicator.handle(event, cx);
                }
            });
        }
        if let Some(indicator) = &mut indicator {
            cx.update(|cx| indicator.follow_pointer(cx));
        }
        if let Some(notice) = &mut paste_notice {
            cx.update(|_| notice.maintain());
        }
        let mut animating = indicator
            .as_ref()
            .is_some_and(|indicator| !indicator.is_at_rest())
            || paste_notice
                .as_ref()
                .is_some_and(|notice| !notice.is_at_rest());
        if ui.status_actions.is_some() {
            cx.update(|_| crate::status_item::animate());
            animating |= crate::status_item::is_animating();
            if Instant::now() >= update_check_at {
                update_check_at = Instant::now() + UPDATE_CHECK_INTERVAL;
                let pending = crate::update_check::pending_update();
                cx.update(|_| crate::status_item::set_pending_update(pending));
            }
        }
        while let Some(action) = ui
            .status_actions
            .as_ref()
            .and_then(|actions| actions.try_recv().ok())
        {
            cx.update(|cx| match action {
                StatusItemAction::OpenSettings => {
                    ui.open_pane(cx, |window, cx| window.show_settings(cx))
                }
                StatusItemAction::OpenProviders => {
                    ui.open_pane(cx, |window, cx| window.show_providers(cx))
                }
                StatusItemAction::OpenModels => {
                    ui.open_pane(cx, |window, cx| window.show_models(cx))
                }
                StatusItemAction::OpenMicrophone => {
                    ui.open_pane(cx, |window, cx| window.show_microphone(cx))
                }
                StatusItemAction::OpenPostProcessing => {
                    ui.open_pane(cx, |window, cx| window.show_post_processing(cx))
                }
                StatusItemAction::OpenHud => ui.open_pane(cx, |window, cx| window.show_hud(cx)),
                StatusItemAction::OpenHistory => {
                    ui.open_pane(cx, |window, cx| window.show_history(cx))
                }
                StatusItemAction::OpenRecovery(id) => {
                    ui.open_pane(cx, |window, cx| window.show_recovery(id, cx))
                }
                StatusItemAction::OpenStatistics => {
                    ui.open_pane(cx, |window, cx| window.show_statistics(cx))
                }
                StatusItemAction::PasteLast => {
                    let _ = ui.listener_controls.try_send(ListenerControl::PasteLast);
                }
                StatusItemAction::SetLanguage(code) => apply_menu_language(&ui, code, cx),
                StatusItemAction::SetMicrophone(device) => apply_menu_microphone(&ui, device, cx),
                StatusItemAction::CopyRecentHistory(id) => {
                    if let Some(history) = &ui.history
                        && let Some(entry) = history.search("").into_iter().find(|e| e.id == id)
                    {
                        #[cfg(target_os = "linux")]
                        if let Err(error) =
                            crate::platform::paste::Clipboard::system().write_text(&entry.text)
                        {
                            tracing::warn!(%error, "could not copy recent dictation");
                        }
                        #[cfg(not(target_os = "linux"))]
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(entry.text));
                    }
                }
                StatusItemAction::RestartToUpdate => restart_to_update(&ui, cx),
                StatusItemAction::Quit => cx.quit(),
            });
        }
        if animating {
            cx.background_executor().timer(ACTIVE_UI_TURN).await;
        } else {
            // Nothing is recording, pending or fading on screen: sleep until
            // a sender rings instead of turning at display rate.
            UI_WAKE
                .ring_or(cx.background_executor().timer(IDLE_UI_TURN))
                .await;
        }
    }
}

const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// Updates the active primary model's spoken language from the menu bar and
/// syncs the open preferences window if visible.
fn apply_menu_language(ui: &Ui, code: String, cx: &mut App) {
    if ui.preview.is_some() {
        return;
    }
    match crate::openrouter::update_config(|config| {
        let mut next = config.clone();
        next.transcription.language = code.clone();
        if let Some(primary) = next.transcription.models.first().cloned() {
            crate::providers::initialize_model(&mut next, &primary, None);
            let key = crate::providers::ModelRef::parse(&primary).key();
            if let Some(options) = next.transcription.model_options.get_mut(&key) {
                options.language = code.clone();
            }
        }
        Ok(next)
    }) {
        Ok(config) => {
            if let Some(window) = *ui.app_window.borrow() {
                let _ = window.update(cx, |view, _, cx| {
                    view.sync_external_openrouter_config(config, cx);
                });
            }
        }
        Err(error) => tracing::warn!(%error, "could not update spoken language from menu bar"),
    }
}

/// Updates the saved microphone selection from the menu bar (applied between
/// clips) and syncs the open preferences window if visible.
fn apply_menu_microphone(ui: &Ui, device: Option<String>, cx: &mut App) {
    if ui.preview.is_some() {
        return;
    }
    let result = crate::app_settings::AppSettings::load().and_then(|mut settings| {
        settings.microphone = device.clone();
        settings.save()?;
        settings.apply_runtime();
        Ok(())
    });
    match result {
        Ok(()) => {
            if let Some(window) = *ui.app_window.borrow() {
                let _ = window.update(cx, |view, _, cx| {
                    view.sync_external_microphone(device, cx);
                });
            }
        }
        Err(error) => tracing::warn!(%error, "could not update microphone from menu bar"),
    }
}

/// Commits any field being edited, then hands off to the installed bundle.
/// When that cannot start, the window's update notice explains why.
fn restart_to_update(ui: &Ui, cx: &mut App) {
    let window = *ui.app_window.borrow();
    if let Some(window) = window {
        let _ = window.update(cx, |view, _, cx| view.finish_editing(cx));
    }
    let restarted = crate::update_check::bundle_path()
        .is_some_and(|bundle| crate::update_check::relaunch_and_quit(&bundle));
    if !restarted {
        ui.open_pane(cx, |window, cx| {
            window.show_update_error(
                crate::i18n::t("Could not restart automatically. Quit and open Endu again.").into(),
                cx,
            );
        });
    }
}

fn spawn_hud_preview(
    sender: crate::dictation_indicator::DictationIndicatorSender,
    cancel: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        // Cycles in turn: normal speech ending in a check; a muted microphone
        // ("No audio" while recording and at the end); quiet speech ("Low audio").
        for cycle in 0..=u64::MAX {
            let job_id = cycle;
            cancel.store(false, Ordering::Release);
            sender.send(DictationIndicatorEvent::Preparing);
            thread::sleep(Duration::from_millis(900));
            sender.send(DictationIndicatorEvent::Started);
            thread::sleep(Duration::from_millis(450));
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(4) {
                let wave = (started.elapsed().as_secs_f32() * 5.0).sin() * 0.5 + 0.5;
                let gain = match cycle % 3 {
                    0 => 1.0,
                    1 => 0.0,
                    _ => 0.012,
                };
                sender.send(DictationIndicatorEvent::Meter {
                    average: (0.025 + wave * 0.09) * gain,
                    peak: (0.15 + wave * 0.55) * gain,
                });
                thread::sleep(Duration::from_millis(20));
            }
            sender.send(DictationIndicatorEvent::Submitted { job_id });
            if cycle % 3 == 2 {
                sender.send(DictationIndicatorEvent::JobQuiet { job_id });
            }
            sender.send(DictationIndicatorEvent::Transcribing { job_id });
            let transcribing_started = Instant::now();
            let mut stopped = false;
            while transcribing_started.elapsed() < Duration::from_millis(2_500) {
                if cancel.swap(false, Ordering::AcqRel) {
                    stopped = true;
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            sender.send(if stopped {
                DictationIndicatorEvent::JobCancelled { job_id }
            } else if cycle % 3 == 1 {
                DictationIndicatorEvent::JobNoAudio { job_id }
            } else {
                DictationIndicatorEvent::JobCompleted { job_id }
            });
            thread::sleep(Duration::from_secs(2));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn menu_actions_reopen_a_closed_window(cx: &mut gpui::TestAppContext) {
        use crate::app_window::{
            PreviewPane, ShowHistory, ShowHud, ShowMicrophone, ShowModels, ShowPostProcessing,
            ShowProviders, ShowSettings, ShowStatistics,
        };

        let (listener_controls, _controls) = crate::listener::control_channel(1);
        let ui = Rc::new(Ui {
            app_window: Rc::new(RefCell::new(None)),
            listener_start: None,
            history: None,
            listener_controls,
            status_actions: None,
            preview: Some(AppWindowPreview {
                pane: PreviewPane::Settings,
                onboarding: false,
                permissions_missing: false,
                open_history_retention: false,
                appearance: crate::appearance::Appearance::System,
                language: crate::i18n::LanguagePreference::English,
            }),
        });
        cx.update(|cx| install_menus(cx, &ui));
        let actions: [&dyn gpui::Action; 8] = [
            &ShowSettings,
            &ShowMicrophone,
            &ShowPostProcessing,
            &ShowModels,
            &ShowProviders,
            &ShowHud,
            &ShowHistory,
            &ShowStatistics,
        ];
        for action in actions {
            cx.update(|cx| {
                assert!(cx.windows().is_empty());
                assert!(cx.is_action_available(action));
                cx.dispatch_action(action);
            });
            cx.run_until_parked();
            cx.update(|cx| assert_eq!(cx.windows().len(), 1));
            let handle = ui.app_window.borrow_mut().take().unwrap();
            cx.update(|cx| {
                handle
                    .update(cx, |_, window, _| window.remove_window())
                    .unwrap();
            });
        }
    }

    #[test]
    fn dockless_startup_stays_quiet_only_when_setup_and_menu_bar_are_ready() {
        for setup_ready in [false, true] {
            for onboarding_completed in [false, true] {
                for status_item_available in [false, true] {
                    assert_eq!(
                        should_open_app_on_launch(
                            false,
                            setup_ready,
                            onboarding_completed,
                            status_item_available,
                            false,
                        ),
                        !(setup_ready && onboarding_completed && status_item_available),
                    );
                    assert!(should_open_app_on_launch(
                        true,
                        setup_ready,
                        onboarding_completed,
                        status_item_available,
                        false,
                    ));
                    // Autostart stays minimized whenever setup and onboarding
                    // are complete, even before GNOME Shell finishes loading
                    // the AppIndicator watcher or when show_dock_icon is true.
                    for show_dock_icon in [false, true] {
                        assert_eq!(
                            should_open_app_on_launch(
                                show_dock_icon,
                                setup_ready,
                                onboarding_completed,
                                status_item_available,
                                true,
                            ),
                            !(setup_ready && onboarding_completed),
                        );
                    }
                }
            }
        }
    }
}

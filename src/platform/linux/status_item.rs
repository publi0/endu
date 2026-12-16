//! Linux system tray via D-Bus StatusNotifierItem (`org.kde.StatusNotifierItem`)
//! and `com.canonical.dbusmenu`, built directly on `zbus` with zero C/GTK/
//! libappindicator runtime dependencies.
//!
//! Tested against older GNOME 40 (RHEL 9.9 with `gnome-shell-extension-appindicator`),
//! GNOME 45+, KDE Plasma, XFCE, and Waybar:
//! - Supplies inline ARGB32 `IconPixmap` bitmaps alongside `IconName = "endu"`
//!   so GNOME 40 renders the icon even without a system icon cache update.
//! - Subscribes to `NameOwnerChanged` for `org.kde.StatusNotifierWatcher` and
//!   re-registers automatically when GNOME Shell or the AppIndicator extension
//!   restarts or is enabled after Endu launches.
//! - `installed()` returns `true` only when a `StatusNotifierWatcher` owns the
//!   bus name and registration succeeded, so vanilla GNOME 40 without the
//!   AppIndicator extension still opens the Settings window on launch.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use color_eyre::eyre::Result;
use zbus::blocking::fdo::DBusProxy;
use zbus::blocking::{Connection, MessageIterator};
use zbus::names::{BusName, WellKnownName};
use zbus::zvariant::{ObjectPath, OwnedValue, Str, Value};
use zbus::{MatchRule, interface};

use super::tray_icon::{
    MENU_ID_ROOT, MenuPropValue, MenuRow, MenuSnapshot, RecentDictation, render_tray_pixmap,
};
use crate::dictation_indicator::DictationIndicatorEvent;
use crate::status_item::{IconActivity, IconPhase, StatusItemAction, recent_failures};

const SNI_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";
const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const INSTALL_HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(250);

type DbusMenuItem = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);
type PixmapSet = Vec<(i32, i32, Vec<u8>)>;
type ToolTip = (String, PixmapSet, String, String);

#[derive(Clone, Copy)]
enum SignalKind {
    Icon,
    ToolTip,
    MenuLayout,
    MenuProperties,
}

struct SharedState {
    activity: IconActivity,
    ready_to_paste: bool,
    pending_update: Option<String>,
    history: Option<crate::history::History>,
    recovery: Option<crate::recording_recovery::RecordingRecovery>,
    menu_revision: u32,
    menu_snapshot: MenuSnapshot,
    icon_theme_path: String,
}

impl Default for SharedState {
    fn default() -> Self {
        let icon_theme_path = dirs::data_dir()
            .map(|dir| dir.join("icons"))
            .filter(|dir| dir.is_dir())
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self {
            activity: IconActivity::default(),
            ready_to_paste: false,
            pending_update: None,
            history: None,
            recovery: None,
            menu_revision: 1,
            menu_snapshot: MenuSnapshot::default(),
            icon_theme_path,
        }
    }
}

struct TrayRuntime {
    state: Arc<Mutex<SharedState>>,
    signals: SyncSender<SignalKind>,
}

static RUNTIME: OnceLock<TrayRuntime> = OnceLock::new();
static REGISTERED: AtomicBool = AtomicBool::new(false);

static PIXMAPS_IDLE: LazyLock<PixmapSet> =
    LazyLock::new(|| build_pixmap_set(IconPhase::Idle, false));
static PIXMAPS_READY: LazyLock<PixmapSet> =
    LazyLock::new(|| build_pixmap_set(IconPhase::Idle, true));
static PIXMAPS_RECORDING: LazyLock<PixmapSet> =
    LazyLock::new(|| build_pixmap_set(IconPhase::Recording, false));
static PIXMAPS_PROCESSING: LazyLock<PixmapSet> =
    LazyLock::new(|| build_pixmap_set(IconPhase::Processing, false));

fn build_pixmap_set(phase: IconPhase, ready_to_paste: bool) -> PixmapSet {
    [22, 32]
        .into_iter()
        .map(|size| render_tray_pixmap(size, phase, ready_to_paste))
        .collect()
}

fn send_action(tx: &SyncSender<StatusItemAction>, action: StatusItemAction) {
    let _ = tx.try_send(action);
    crate::desktop::wake_ui();
}

pub fn install() -> Result<Receiver<StatusItemAction>> {
    let (action_tx, action_rx) = sync_channel(16);
    let (signal_tx, signal_rx) = sync_channel(16);
    let state = Arc::new(Mutex::new(SharedState::default()));

    let _ = RUNTIME.set(TrayRuntime {
        state: Arc::clone(&state),
        signals: signal_tx.clone(),
    });

    let (ready_tx, ready_rx) = sync_channel(1);
    let _ = thread::Builder::new()
        .name("endu-tray".into())
        .spawn(move || {
            run_tray_service(state, action_tx, signal_tx, signal_rx, ready_tx);
        });

    let _ = ready_rx.recv_timeout(INSTALL_HANDSHAKE_TIMEOUT);
    Ok(action_rx)
}

pub fn set_stores(
    history: Option<crate::history::History>,
    recovery: Option<crate::recording_recovery::RecordingRecovery>,
) {
    if let Some(rt) = RUNTIME.get() {
        let mut guard = rt.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.history = history;
        guard.recovery = recovery;
        drop(guard);
        let _ = rt.signals.try_send(SignalKind::MenuLayout);
    }
}

pub fn installed() -> bool {
    REGISTERED.load(Ordering::Acquire)
}

pub fn handle_indicator(event: DictationIndicatorEvent) {
    if matches!(event, DictationIndicatorEvent::Meter { .. }) {
        return;
    }
    let Some(rt) = RUNTIME.get() else {
        return;
    };
    let changed = {
        let mut guard = rt.state.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.activity.phase();
        guard.activity.apply(event);
        guard.activity.phase() != before
    };
    if changed {
        let _ = rt.signals.try_send(SignalKind::Icon);
        let _ = rt.signals.try_send(SignalKind::ToolTip);
        let _ = rt.signals.try_send(SignalKind::MenuLayout);
    }
}

pub fn animate() {}

pub fn is_animating() -> bool {
    false
}

pub fn set_ready_to_paste(ready: bool) {
    let Some(rt) = RUNTIME.get() else {
        return;
    };
    let changed = {
        let mut guard = rt.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.ready_to_paste == ready {
            false
        } else {
            guard.ready_to_paste = ready;
            true
        }
    };
    if changed {
        let _ = rt.signals.try_send(SignalKind::Icon);
        let _ = rt.signals.try_send(SignalKind::MenuLayout);
    }
}

pub fn set_pending_update(version: Option<String>) {
    let Some(rt) = RUNTIME.get() else {
        return;
    };
    let changed = {
        let mut guard = rt.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.pending_update == version {
            false
        } else {
            guard.pending_update = version;
            true
        }
    };
    if changed {
        let _ = rt.signals.try_send(SignalKind::MenuLayout);
    }
}

struct StatusNotifierItem {
    state: Arc<Mutex<SharedState>>,
    actions: SyncSender<StatusItemAction>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl StatusNotifierItem {
    #[zbus(property)]
    fn category(&self) -> &'static str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &'static str {
        "endu"
    }

    #[zbus(property)]
    fn title(&self) -> &'static str {
        "Endu"
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "Active"
    }

    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }

    #[zbus(property)]
    fn icon_name(&self) -> &'static str {
        "endu"
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match guard.activity.phase() {
            IconPhase::Recording => PIXMAPS_RECORDING.clone(),
            IconPhase::Processing => PIXMAPS_PROCESSING.clone(),
            IconPhase::Idle if guard.ready_to_paste => PIXMAPS_READY.clone(),
            IconPhase::Idle => PIXMAPS_IDLE.clone(),
        }
    }

    #[zbus(property)]
    fn overlay_icon_name(&self) -> &'static str {
        ""
    }

    #[zbus(property)]
    fn overlay_icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        Vec::new()
    }

    #[zbus(property)]
    fn attention_icon_name(&self) -> &'static str {
        ""
    }

    #[zbus(property)]
    fn attention_icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        Vec::new()
    }

    #[zbus(property)]
    fn attention_movie_name(&self) -> &'static str {
        ""
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .icon_theme_path
            .clone()
    }

    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'static> {
        ObjectPath::from_static_str_unchecked(MENU_PATH)
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn tool_tip(&self) -> ToolTip {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let title = guard.activity.phase().label().to_owned();
        (
            "endu".to_owned(),
            Vec::new(),
            title,
            format!("Endu {}", env!("CARGO_PKG_VERSION")),
        )
    }

    fn activate(&self, _x: i32, _y: i32) {
        send_action(&self.actions, StatusItemAction::OpenSettings);
    }

    fn provide_xdg_activation_token(&self, _token: &str) {}

    fn secondary_activate(&self, _x: i32, _y: i32) {}

    fn x_ayatana_secondary_activate(&self, _timestamp: u32) {}

    fn context_menu(&self, _x: i32, _y: i32) {}

    fn scroll(&self, _delta: i32, _orientation: &str) {}
}

fn prop_value_to_owned(value: MenuPropValue) -> OwnedValue {
    match value {
        MenuPropValue::Str(s) => OwnedValue::from(Str::from(s)),
        MenuPropValue::Bool(b) => OwnedValue::from(b),
        MenuPropValue::Int(i) => OwnedValue::from(i),
    }
}

fn props_to_map(props: Vec<(&'static str, MenuPropValue)>) -> HashMap<String, OwnedValue> {
    props
        .into_iter()
        .map(|(name, value)| (name.to_owned(), prop_value_to_owned(value)))
        .collect()
}

fn encode_menu_row(row: &MenuRow, recursion_depth: i32, property_names: &[String]) -> DbusMenuItem {
    let props = props_to_map(MenuSnapshot::row_properties(row, property_names));
    let children = if recursion_depth == 0 || row.children.is_empty() {
        Vec::new()
    } else {
        let next_depth = if recursion_depth < 0 {
            -1
        } else {
            recursion_depth - 1
        };
        row.children
            .iter()
            .filter_map(|child| {
                let item = encode_menu_row(child, next_depth, property_names);
                OwnedValue::try_from(Value::from(item)).ok()
            })
            .collect()
    };
    (row.id, props, children)
}

fn build_menu_snapshot(state: &Arc<Mutex<SharedState>>) -> MenuSnapshot {
    let (phase, ready_to_paste, history, recovery, pending_update) = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        (
            guard.activity.phase(),
            guard.ready_to_paste,
            guard.history.clone(),
            guard.recovery.clone(),
            guard.pending_update.clone(),
        )
    };

    let failed_ids = if let Some(recovery_store) = recovery {
        let entries = recovery_store.entries("");
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        recent_failures(&entries, now_ms)
    } else {
        Vec::new()
    };

    let recent: Vec<RecentDictation> = history
        .map(|store| {
            store
                .search("")
                .into_iter()
                .take(5)
                .map(|entry| RecentDictation {
                    id: entry.id,
                    text: entry.text,
                    application: entry.application,
                })
                .collect()
        })
        .unwrap_or_default();

    let active_language = crate::openrouter::configured_language();

    MenuSnapshot::build(
        phase,
        ready_to_paste,
        crate::app_settings::dictation_mode(),
        &failed_ids,
        &recent,
        &active_language,
        pending_update.as_deref(),
    )
}

fn current_or_build_snapshot(state: &Arc<Mutex<SharedState>>) -> MenuSnapshot {
    let cached = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.menu_snapshot.is_empty() {
            None
        } else {
            Some(guard.menu_snapshot.clone())
        }
    };
    if let Some(snapshot) = cached {
        return snapshot;
    }
    let fresh = build_menu_snapshot(state);
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    guard.menu_snapshot = fresh.clone();
    fresh
}

struct DbusMenu {
    state: Arc<Mutex<SharedState>>,
    actions: SyncSender<StatusItemAction>,
    signals: SyncSender<SignalKind>,
}

impl DbusMenu {
    fn rebuild_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: &[String],
    ) -> (u32, DbusMenuItem) {
        let snapshot = build_menu_snapshot(&self.state);
        // `GetLayout` must return the current revision unchanged: hosts
        // compare it with the revision from `LayoutUpdated`/`AboutToShow`
        // and re-fetch while it keeps moving, which would loop the menu.
        let revision = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.menu_snapshot = snapshot.clone();
            guard.menu_revision
        };

        if parent_id != MENU_ID_ROOT {
            let item = snapshot
                .row(parent_id)
                .map(|row| encode_menu_row(row, recursion_depth, property_names))
                .unwrap_or_else(|| (parent_id, HashMap::new(), Vec::new()));
            return (revision, item);
        }

        let children = if recursion_depth == 0 {
            Vec::new()
        } else {
            let next_depth = if recursion_depth < 0 {
                -1
            } else {
                recursion_depth - 1
            };
            snapshot
                .rows
                .iter()
                .filter_map(|row| {
                    let item = encode_menu_row(row, next_depth, property_names);
                    OwnedValue::try_from(Value::from(item)).ok()
                })
                .collect()
        };

        let root_props = props_to_map(MenuSnapshot::root_properties(property_names));
        (revision, (MENU_ID_ROOT, root_props, children))
    }

    fn refresh_if_changed(&self) -> bool {
        let fresh = build_menu_snapshot(&self.state);
        let changed = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.menu_snapshot == fresh {
                false
            } else {
                guard.menu_snapshot = fresh;
                guard.menu_revision = guard.menu_revision.wrapping_add(1).max(1);
                true
            }
        };
        if changed {
            let _ = self.signals.try_send(SignalKind::MenuProperties);
        }
        changed
    }
}

#[interface(name = "com.canonical.dbusmenu")]
impl DbusMenu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn text_direction(&self) -> &'static str {
        "ltr"
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "normal"
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        let path = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .icon_theme_path
            .clone();
        if path.is_empty() {
            Vec::new()
        } else {
            vec![path]
        }
    }

    fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: Vec<String>,
    ) -> (u32, DbusMenuItem) {
        self.rebuild_layout(parent_id, recursion_depth, &property_names)
    }

    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        let snapshot = current_or_build_snapshot(&self.state);
        snapshot
            .group_properties(&ids, &property_names)
            .into_iter()
            .map(|(id, props)| (id, props_to_map(props)))
            .collect()
    }

    fn get_property(&self, id: i32, name: &str) -> zbus::fdo::Result<OwnedValue> {
        let snapshot = current_or_build_snapshot(&self.state);
        snapshot
            .property(id, name)
            .map(prop_value_to_owned)
            .ok_or_else(|| zbus::fdo::Error::Failed(format!("unknown menu property {id}:{name}")))
    }

    fn event(&self, id: i32, event_id: &str, _data: Value<'_>, _timestamp: u32) {
        if event_id != "clicked" {
            return;
        }
        let action = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .menu_snapshot
            .action(id);
        if let Some(action) = action {
            send_action(&self.actions, action);
        }
    }

    fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        for (id, event_id, _, _) in events {
            if event_id == "clicked" {
                let action = self
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .menu_snapshot
                    .action(id);
                if let Some(action) = action {
                    send_action(&self.actions, action);
                }
            }
        }
        Vec::new()
    }

    fn about_to_show(&self, _id: i32) -> bool {
        self.refresh_if_changed()
    }

    fn about_to_show_group(&self, ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        if self.refresh_if_changed() {
            (ids, Vec::new())
        } else {
            (Vec::new(), Vec::new())
        }
    }
}

fn emit_items_properties_updated(conn: &Connection, snapshot: &MenuSnapshot) {
    let updated: Vec<(i32, HashMap<String, OwnedValue>)> = snapshot
        .all_child_properties()
        .into_iter()
        .map(|(id, props)| (id, props_to_map(props)))
        .collect();
    let removed: Vec<(i32, Vec<String>)> = Vec::new();
    let _ = conn.emit_signal(
        None::<BusName<'_>>,
        MENU_PATH,
        "com.canonical.dbusmenu",
        "ItemsPropertiesUpdated",
        &(updated, removed),
    );
}

fn run_tray_service(
    state: Arc<Mutex<SharedState>>,
    actions: SyncSender<StatusItemAction>,
    signal_tx: SyncSender<SignalKind>,
    signal_rx: Receiver<SignalKind>,
    ready_tx: SyncSender<()>,
) {
    let Ok(conn) = Connection::session() else {
        tracing::debug!("session D-Bus unavailable; Linux tray icon disabled");
        let _ = ready_tx.try_send(());
        return;
    };

    let sni = StatusNotifierItem {
        state: Arc::clone(&state),
        actions: actions.clone(),
    };
    let menu = DbusMenu {
        state: Arc::clone(&state),
        actions,
        signals: signal_tx,
    };
    if conn.object_server().at(SNI_PATH, sni).is_err()
        || conn.object_server().at(MENU_PATH, menu).is_err()
    {
        let _ = ready_tx.try_send(());
        return;
    }

    let bus_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    if let Ok(well_known) = WellKnownName::try_from(bus_name.as_str()) {
        let _ = conn.request_name(well_known);
    }

    // Subscribe to `NameOwnerChanged` for `org.kde.StatusNotifierWatcher`
    // BEFORE checking `NameHasOwner` so a watcher starting concurrently is
    // never missed.
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .and_then(|b| b.interface("org.freedesktop.DBus"))
        .and_then(|b| b.member("NameOwnerChanged"))
        .and_then(|b| b.arg(0, WATCHER_NAME))
        .map(|b| b.build());

    let watcher_stream = rule
        .ok()
        .and_then(|r| MessageIterator::for_match_rule(r, &conn, Some(16)).ok());

    if watcher_has_owner(&conn) && register_with_watcher(&conn, &bus_name) {
        REGISTERED.store(true, Ordering::Release);
    }
    let _ = ready_tx.try_send(());

    // Dedicated blocking signal pump thread (zero polling).
    let signal_conn = conn.clone();
    let signal_state = Arc::clone(&state);
    let _ = thread::Builder::new()
        .name("endu-tray-signals".into())
        .spawn(move || {
            while let Ok(kind) = signal_rx.recv() {
                if !REGISTERED.load(Ordering::Acquire) {
                    continue;
                }
                match kind {
                    SignalKind::Icon => {
                        let _ = signal_conn.emit_signal(
                            None::<BusName<'_>>,
                            SNI_PATH,
                            "org.kde.StatusNotifierItem",
                            "NewIcon",
                            &(),
                        );
                    }
                    SignalKind::ToolTip => {
                        let _ = signal_conn.emit_signal(
                            None::<BusName<'_>>,
                            SNI_PATH,
                            "org.kde.StatusNotifierItem",
                            "NewToolTip",
                            &(),
                        );
                    }
                    SignalKind::MenuLayout => {
                        let snapshot = build_menu_snapshot(&signal_state);
                        let rev = {
                            let mut guard = signal_state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.menu_snapshot = snapshot.clone();
                            guard.menu_revision = guard.menu_revision.wrapping_add(1).max(1);
                            guard.menu_revision
                        };
                        emit_items_properties_updated(&signal_conn, &snapshot);
                        let _ = signal_conn.emit_signal(
                            None::<BusName<'_>>,
                            MENU_PATH,
                            "com.canonical.dbusmenu",
                            "LayoutUpdated",
                            &(rev, MENU_ID_ROOT),
                        );
                    }
                    SignalKind::MenuProperties => {
                        let snapshot = current_or_build_snapshot(&signal_state);
                        emit_items_properties_updated(&signal_conn, &snapshot);
                    }
                }
            }
        });

    let Some(stream) = watcher_stream else {
        // Keep the connection alive even if match-rule subscription failed.
        loop {
            thread::park();
        }
    };

    for msg in stream {
        let Ok(msg) = msg else {
            break;
        };
        if let Ok((name, _old_owner, new_owner)) =
            msg.body().deserialize::<(String, String, String)>()
            && name == WATCHER_NAME
        {
            if new_owner.is_empty() {
                REGISTERED.store(false, Ordering::Release);
            } else if register_with_watcher(&conn, &bus_name) {
                REGISTERED.store(true, Ordering::Release);
                let _ = conn.emit_signal(
                    None::<BusName<'_>>,
                    SNI_PATH,
                    "org.kde.StatusNotifierItem",
                    "NewIcon",
                    &(),
                );
                let _ = conn.emit_signal(
                    None::<BusName<'_>>,
                    SNI_PATH,
                    "org.kde.StatusNotifierItem",
                    "NewToolTip",
                    &(),
                );
            }
        }
    }
    REGISTERED.store(false, Ordering::Release);
}

fn watcher_has_owner(conn: &Connection) -> bool {
    let Ok(proxy) = DBusProxy::new(conn) else {
        return false;
    };
    let Ok(name) = BusName::try_from(WATCHER_NAME) else {
        return false;
    };
    proxy.name_has_owner(name).unwrap_or(false)
}

fn register_with_watcher(conn: &Connection, bus_name: &str) -> bool {
    conn.call_method(
        Some(WATCHER_NAME),
        WATCHER_PATH,
        Some(WATCHER_NAME),
        "RegisterStatusNotifierItem",
        &(bus_name,),
    )
    .is_ok()
}

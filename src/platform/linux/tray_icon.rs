//! Pure-Rust tray icon rasterizer (ARGB32 network byte order) and dbusmenu
//! helpers shared with macOS unit tests (`linux_pure`).
//!
//! Older GNOME 40 (`gnome-shell-extension-appindicator` on RHEL 9.9) often
//! cannot resolve user-installed SVGs from `~/.local/share/icons` without a
//! system icon cache rebuild; supplying inline `IconPixmap` bitmaps ensures
//! the tray icon renders crisply on GNOME 40+, KDE Plasma, XFCE, and Waybar.

use crate::i18n::t;
use crate::status_item::{IconPhase, StatusItemAction, recovery_menu_label, status_headline};

/// Escapes underscores for `com.canonical.dbusmenu` labels, where a single `_`
/// is interpreted as a keyboard mnemonic accelerator.
pub(crate) fn escape_dbusmenu_label(label: &str) -> String {
    label.replace('_', "__")
}

/// Stable `com.canonical.dbusmenu` item IDs so optional rows (recent failures,
/// pending update) never shift the IDs of permanent actions or race with clicks.
pub(crate) const MENU_ID_ROOT: i32 = 0;
const MENU_ID_HEADLINE: i32 = 1;
const MENU_ID_HEADLINE_SEP: i32 = 2;
const MENU_ID_RECOVERY: i32 = 3;
const MENU_ID_RECOVERY_SEP: i32 = 4;
const MENU_ID_OPEN_SETTINGS: i32 = 10;
const MENU_ID_PASTE_LAST: i32 = 11;
const MENU_ID_HISTORY: i32 = 12;
const MENU_ID_MODELS: i32 = 13;
const MENU_ID_PROVIDERS: i32 = 14;
const MENU_ID_UPDATE_SEP: i32 = 20;
const MENU_ID_UPDATE: i32 = 21;
const MENU_ID_QUIT_SEP: i32 = 30;
const MENU_ID_QUIT: i32 = 31;

/// Pure D-Bus property value used by `com.canonical.dbusmenu`, kept free of
/// `zbus` types so macOS tests verify the full Linux tray menu contract.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MenuPropValue {
    Str(String),
    Bool(bool),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MenuRow {
    pub(crate) id: i32,
    pub(crate) props: Vec<(&'static str, MenuPropValue)>,
    pub(crate) action: Option<StatusItemAction>,
}

/// Snapshot of the tray menu served by `GetLayout`, `GetGroupProperties`,
/// `GetProperty`, `AboutToShow`, and `ItemsPropertiesUpdated`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct MenuSnapshot {
    pub(crate) rows: Vec<MenuRow>,
}

impl MenuSnapshot {
    pub(crate) fn build(
        phase: IconPhase,
        ready_to_paste: bool,
        mode: crate::app_settings::DictationMode,
        failed_ids: &[String],
        pending_update: Option<&str>,
    ) -> Self {
        let mut rows = Vec::with_capacity(12);

        let headline = status_headline(phase, ready_to_paste, false, mode, None);
        rows.push(Self::label_row(MENU_ID_HEADLINE, &headline, false, None));
        rows.push(Self::separator_row(MENU_ID_HEADLINE_SEP));

        if !failed_ids.is_empty() {
            let label = recovery_menu_label(failed_ids.len());
            let action = if failed_ids.len() == 1 {
                StatusItemAction::OpenRecovery(failed_ids[0].clone())
            } else {
                StatusItemAction::OpenHistory
            };
            rows.push(Self::label_row(
                MENU_ID_RECOVERY,
                &label,
                true,
                Some(action),
            ));
            rows.push(Self::separator_row(MENU_ID_RECOVERY_SEP));
        }

        rows.push(Self::label_row(
            MENU_ID_OPEN_SETTINGS,
            t("Open Settings"),
            true,
            Some(StatusItemAction::OpenSettings),
        ));
        rows.push(Self::label_row(
            MENU_ID_PASTE_LAST,
            t("Paste Last Dictation"),
            true,
            Some(StatusItemAction::PasteLast),
        ));
        rows.push(Self::label_row(
            MENU_ID_HISTORY,
            t("History"),
            true,
            Some(StatusItemAction::OpenHistory),
        ));
        rows.push(Self::label_row(
            MENU_ID_MODELS,
            t("Models"),
            true,
            Some(StatusItemAction::OpenModels),
        ));
        rows.push(Self::label_row(
            MENU_ID_PROVIDERS,
            t("Providers"),
            true,
            Some(StatusItemAction::OpenProviders),
        ));

        if let Some(version) = pending_update {
            rows.push(Self::separator_row(MENU_ID_UPDATE_SEP));
            rows.push(Self::label_row(
                MENU_ID_UPDATE,
                &tf!("Restart to Update to Endu {version}", version = version),
                true,
                Some(StatusItemAction::RestartToUpdate),
            ));
        }

        rows.push(Self::separator_row(MENU_ID_QUIT_SEP));
        rows.push(Self::label_row(
            MENU_ID_QUIT,
            t("Quit Endu"),
            true,
            Some(StatusItemAction::Quit),
        ));

        Self { rows }
    }

    fn label_row(id: i32, label: &str, enabled: bool, action: Option<StatusItemAction>) -> MenuRow {
        MenuRow {
            id,
            props: vec![
                ("type", MenuPropValue::Str("standard".to_owned())),
                ("label", MenuPropValue::Str(escape_dbusmenu_label(label))),
                ("enabled", MenuPropValue::Bool(enabled)),
                ("visible", MenuPropValue::Bool(true)),
            ],
            action,
        }
    }

    fn separator_row(id: i32) -> MenuRow {
        MenuRow {
            id,
            props: vec![
                ("type", MenuPropValue::Str("separator".to_owned())),
                ("visible", MenuPropValue::Bool(true)),
            ],
            action: None,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub(crate) fn root_properties(property_names: &[String]) -> Vec<(&'static str, MenuPropValue)> {
        let mut props = Vec::new();
        if want_prop(property_names, "children-display") {
            props.push(("children-display", MenuPropValue::Str("submenu".to_owned())));
        }
        props
    }

    pub(crate) fn row(&self, id: i32) -> Option<&MenuRow> {
        self.rows.iter().find(|row| row.id == id)
    }

    pub(crate) fn action(&self, id: i32) -> Option<StatusItemAction> {
        self.row(id).and_then(|row| row.action.clone())
    }

    pub(crate) fn row_properties(
        row: &MenuRow,
        property_names: &[String],
    ) -> Vec<(&'static str, MenuPropValue)> {
        row.props
            .iter()
            .filter(|(name, _)| want_prop(property_names, name))
            .cloned()
            .collect()
    }

    /// Implements `com.canonical.dbusmenu.GetGroupProperties`.
    ///
    /// Per the spec (and required by GNOME 40's `gnome-shell-extension-appindicator`,
    /// which fetches only `["type", "children-display"]` in `GetLayout` and then
    /// requests all item labels via `GetGroupProperties(ids, [])`):
    /// - An empty `ids` list returns every item (root `0` plus all children).
    /// - Requesting root `0` returns `children-display = "submenu"` so GNOME's
    ///   `resetProperties()` does not strip the root submenu attribute.
    /// - Separators always include `type = "separator"` so `resetProperties()`
    ///   does not revert them to blank standard rows.
    pub(crate) fn group_properties(
        &self,
        ids: &[i32],
        property_names: &[String],
    ) -> Vec<(i32, Vec<(&'static str, MenuPropValue)>)> {
        if ids.is_empty() {
            let mut out = Vec::with_capacity(self.rows.len() + 1);
            out.push((MENU_ID_ROOT, Self::root_properties(property_names)));
            for row in &self.rows {
                out.push((row.id, Self::row_properties(row, property_names)));
            }
            return out;
        }
        let mut out = Vec::with_capacity(ids.len());
        for &id in ids {
            if id == MENU_ID_ROOT {
                out.push((MENU_ID_ROOT, Self::root_properties(property_names)));
            } else if let Some(row) = self.row(id) {
                out.push((row.id, Self::row_properties(row, property_names)));
            }
        }
        out
    }

    pub(crate) fn property(&self, id: i32, name: &str) -> Option<MenuPropValue> {
        if id == MENU_ID_ROOT {
            return (name == "children-display").then(|| MenuPropValue::Str("submenu".to_owned()));
        }
        self.row(id)?
            .props
            .iter()
            .find(|(prop_name, _)| *prop_name == name)
            .map(|(_, value)| value.clone())
    }

    /// Returns properties for every row that exists in both snapshots and whose
    /// properties changed, or all rows when `previous` is empty. Used to emit
    /// `ItemsPropertiesUpdated` so GNOME refreshes labels on recycled item IDs.
    pub(crate) fn all_child_properties(&self) -> Vec<(i32, Vec<(&'static str, MenuPropValue)>)> {
        self.rows
            .iter()
            .map(|row| (row.id, row.props.clone()))
            .collect()
    }
}

fn want_prop(property_names: &[String], name: &str) -> bool {
    property_names.is_empty() || property_names.iter().any(|p| p == name)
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

    #[test]
    fn gnome_appindicator_two_step_layout_and_group_properties_returns_all_labels() {
        let snapshot = MenuSnapshot::build(
            IconPhase::Idle,
            false,
            crate::app_settings::DictationMode::TapOrHold,
            &[],
            None,
        );

        // Step 1: GNOME AppIndicator calls GetLayout(0, -1, ["type", "children-display"]).
        let layout_filter = vec!["type".to_owned(), "children-display".to_owned()];
        assert_eq!(
            MenuSnapshot::root_properties(&layout_filter),
            vec![("children-display", MenuPropValue::Str("submenu".to_owned()))]
        );
        let child_ids: Vec<i32> = snapshot.rows.iter().map(|r| r.id).collect();
        for row in &snapshot.rows {
            let filtered = MenuSnapshot::row_properties(row, &layout_filter);
            assert!(
                filtered.iter().any(|(k, _)| *k == "type"),
                "row {} must expose type in GetLayout",
                row.id
            );
            assert!(
                !filtered.iter().any(|(k, _)| *k == "label"),
                "GetLayout must respect property_names filter"
            );
        }

        // Step 2: GNOME AppIndicator calls GetGroupProperties(requested_ids, []).
        let mut requested = vec![MENU_ID_ROOT];
        requested.extend_from_slice(&child_ids);
        let group = snapshot.group_properties(&requested, &[]);
        assert_eq!(group.len(), requested.len());

        // Root preserves children-display="submenu" across GNOME resetProperties().
        assert_eq!(
            group[0],
            (
                MENU_ID_ROOT,
                vec![("children-display", MenuPropValue::Str("submenu".to_owned()))]
            )
        );

        // Every non-separator row has a non-empty label, type="standard", and visible=true;
        // every separator preserves type="separator".
        let mut labeled_count = 0;
        let mut separator_count = 0;
        for (id, props) in &group[1..] {
            let kind = props.iter().find(|(k, _)| *k == "type").map(|(_, v)| v);
            if kind == Some(&MenuPropValue::Str("separator".to_owned())) {
                separator_count += 1;
                assert!(props.contains(&("visible", MenuPropValue::Bool(true))));
            } else {
                assert_eq!(kind, Some(&MenuPropValue::Str("standard".to_owned())));
                let label = props.iter().find(|(k, _)| *k == "label").map(|(_, v)| v);
                match label {
                    Some(MenuPropValue::Str(s)) => {
                        assert!(!s.is_empty(), "row {id} label must not be empty");
                    }
                    other => panic!("row {id} missing string label: {other:?}"),
                }
                labeled_count += 1;
            }
        }
        assert!(labeled_count >= 7, "expected headline + actions + quit");
        assert!(separator_count >= 2);
    }

    #[test]
    fn group_properties_empty_ids_returns_all_items_and_get_property_works() {
        let snapshot = MenuSnapshot::build(
            IconPhase::Recording,
            false,
            crate::app_settings::DictationMode::TapOrHold,
            &["rec-1".to_owned()],
            Some("4.8.0"),
        );

        // Empty ids list returns root + all rows per DBusMenu spec.
        let all = snapshot.group_properties(&[], &[]);
        assert_eq!(all.len(), snapshot.rows.len() + 1);
        assert_eq!(all[0].0, MENU_ID_ROOT);

        // Single-property lookup works for root, headline, recovery, and update rows.
        assert_eq!(
            snapshot.property(MENU_ID_ROOT, "children-display"),
            Some(MenuPropValue::Str("submenu".to_owned()))
        );
        assert_eq!(
            snapshot.property(MENU_ID_HEADLINE, "enabled"),
            Some(MenuPropValue::Bool(false))
        );
        assert_eq!(
            snapshot.property(MENU_ID_QUIT, "enabled"),
            Some(MenuPropValue::Bool(true))
        );
        assert_eq!(snapshot.property(999, "label"), None);

        // Stable IDs mean permanent actions keep identical IDs with or without optional rows.
        let base = MenuSnapshot::build(
            IconPhase::Idle,
            false,
            crate::app_settings::DictationMode::TapOrHold,
            &[],
            None,
        );
        assert_eq!(
            snapshot.action(MENU_ID_OPEN_SETTINGS),
            base.action(MENU_ID_OPEN_SETTINGS)
        );
        assert_eq!(snapshot.action(MENU_ID_QUIT), base.action(MENU_ID_QUIT));
        assert_eq!(
            snapshot.action(MENU_ID_RECOVERY),
            Some(StatusItemAction::OpenRecovery("rec-1".to_owned()))
        );
        assert_eq!(
            snapshot.action(MENU_ID_UPDATE),
            Some(StatusItemAction::RestartToUpdate)
        );
    }
}

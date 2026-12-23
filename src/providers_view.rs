//! Provider credentials and global request limits.

use crate::desktop_ui::{
    ACCENT, LINE, MUTED, NEGATIVE, SETTINGS_CONTROL_WIDTH, SURFACE_HOVER, compact_button,
    layout_item, rgb, settings_panel, settings_row, settings_section_label, toggle,
};
use crate::i18n::t;
use crate::openrouter::{
    Config, KeyStatus,
    settings_view::{self, ConfigChanged, KeyChanged, OpenRouterSettings},
};
use crate::providers::Provider;
use crate::providers::network_check::supported_transports;
use crate::providers::network_check::{CheckOutcome, NetworkChecks};
use crate::text_input::{Changed, Dismissed, EditFinished, Submitted, TextInput};
use gpui::{
    Context, Entity, EventEmitter, FocusHandle, IntoElement, Render, Subscription, Window, div,
    prelude::*, px,
};

/// No credential data is sent to the parent. It can recheck readiness and read
/// the configuration snapshot when it receives this event.
pub struct ProvidersChanged;

#[derive(Clone, Copy)]
enum MicrosoftField {
    Batch,
    Streaming,
    Deployment,
}

impl MicrosoftField {
    const ALL: [Self; 3] = [Self::Batch, Self::Streaming, Self::Deployment];

    fn index(self) -> usize {
        match self {
            Self::Batch => 0,
            Self::Streaming => 1,
            Self::Deployment => 2,
        }
    }

    fn value(self, config: &Config) -> &str {
        match self {
            Self::Batch => &config.microsoft.endpoint,
            Self::Streaming => &config.microsoft.streaming_endpoint,
            Self::Deployment => &config.microsoft.deployment,
        }
    }

    fn set(self, config: &mut Config, value: &str) {
        match self {
            Self::Batch => config.microsoft.endpoint = value.into(),
            Self::Streaming => config.microsoft.streaming_endpoint = value.into(),
            Self::Deployment => config.microsoft.deployment = value.into(),
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Self::Batch => "https://resource.cognitiveservices.azure.com",
            Self::Streaming => "https://resource.services.ai.azure.com",
            Self::Deployment => t("Deployment name"),
        }
    }
}

pub struct ProvidersView {
    preview: bool,
    config: Config,
    keys: Vec<(Provider, Entity<OpenRouterSettings>)>,
    availability: Vec<Provider>,
    microsoft: [Entity<TextInput>; 3],
    microsoft_dirty: [bool; 3],
    microsoft_errors: [Option<String>; 3],
    upload_limit: Entity<TextInput>,
    upload_limit_dirty: bool,
    upload_limit_error: Option<String>,
    global: Entity<OpenRouterSettings>,
    error: Option<String>,
    network_checks: NetworkChecks,
    network_checking: bool,
    retry_error: Option<String>,
    check_error: Option<String>,
    network_toggle_focus: FocusHandle,
    network_check_focus: FocusHandle,
    encoder: Option<&'static str>,
    encoder_focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}
impl EventEmitter<ProvidersChanged> for ProvidersView {}

impl ProvidersView {
    #[cfg(test)]
    pub fn new(preview: bool, cx: &mut Context<Self>) -> Self {
        let loaded = if preview {
            let mut config = Config::default();
            config.microsoft.endpoint = "https://endu-preview.cognitiveservices.azure.com".into();
            Ok(config)
        } else {
            crate::openrouter::load_config().map_err(|error| format!("{error:#}"))
        };
        Self::with_config(preview, loaded, cx)
    }

    pub fn with_config(
        preview: bool,
        loaded: Result<Config, String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (mut config, error) = match loaded {
            Ok(config) => (config, None),
            Err(error) => (Config::default(), Some(error)),
        };
        if preview && config.microsoft.endpoint.is_empty() {
            config.microsoft.endpoint = "https://endu-preview.cognitiveservices.azure.com".into();
        }
        let keys: Vec<_> = Provider::ALL
            .into_iter()
            .map(|provider| {
                let key =
                    settings_view::new_provider_key(provider, preview, Ok(config.clone()), cx);
                if preview {
                    key.update(cx, |view, cx| {
                        view.sync_key_status(KeyStatus::Keychain("demo".into()), cx)
                    });
                }
                (provider, key)
            })
            .collect();
        let global = settings_view::new_global_options(preview, Ok(config.clone()), cx);
        let mut subscriptions = Vec::new();
        let microsoft = MicrosoftField::ALL.map(|field| {
            let input = cx.new(|cx| {
                TextInput::new(cx, field.placeholder(), field.value(&config)).commit_on_blur()
            });
            subscriptions.push(cx.subscribe(&input, move |this, _, _: &Changed, cx| {
                this.microsoft_dirty[field.index()] = true;
                this.microsoft_errors[field.index()] = None;
                cx.notify();
            }));
            subscriptions.push(cx.subscribe(&input, move |this, _, _: &Submitted, cx| {
                this.save_microsoft(field, cx);
            }));
            subscriptions.push(cx.subscribe(&input, move |this, _, _: &EditFinished, cx| {
                this.save_microsoft(field, cx);
            }));
            subscriptions.push(cx.subscribe(&input, move |this, _, _: &Dismissed, cx| {
                this.microsoft_dirty[field.index()] = false;
                this.microsoft_errors[field.index()] = None;
                this.load_microsoft(cx);
                cx.notify();
            }));
            input
        });
        let upload_limit = cx.new(|cx| {
            TextInput::new(
                cx,
                "99",
                config.transcription.corporate_upload_limit_kb.to_string(),
            )
            .commit_on_blur()
        });
        subscriptions.push(cx.subscribe(&upload_limit, |this, _, _: &Changed, cx| {
            this.upload_limit_dirty = true;
            this.upload_limit_error = None;
            cx.notify();
        }));
        subscriptions.push(cx.subscribe(&upload_limit, |this, _, _: &Submitted, cx| {
            this.save_upload_limit(cx);
        }));
        subscriptions.push(
            cx.subscribe(&upload_limit, |this, _, _: &EditFinished, cx| {
                this.save_upload_limit(cx);
            }),
        );
        subscriptions.push(cx.subscribe(&upload_limit, |this, _, _: &Dismissed, cx| {
            this.upload_limit_dirty = false;
            this.upload_limit_error = None;
            this.load_upload_limit(cx);
            cx.notify();
        }));
        for (provider, key) in &keys {
            let provider = *provider;
            subscriptions.push(cx.observe(key, |this, _, cx| {
                // Initial asynchronous lookups notify without KeyChanged.
                // Availability events carry identities only, never keys.
                let available = this.available_providers(cx);
                if this.availability != available {
                    this.availability = available;
                    cx.emit(ProvidersChanged);
                }
                cx.notify();
            }));
            subscriptions.push(cx.subscribe(key, move |this, _, _: &KeyChanged, cx| {
                // Keychain migration may remove a plaintext key. Re-read only
                // the small config file, after the operation has completed.
                this.retry_error = None;
                this.check_error = None;
                if !this.preview {
                    this.network_checks.remove_provider(provider);
                    if let Err(error) = this.network_checks.save() {
                        tracing::warn!(%error, "could not clear network checks after key change");
                    }
                    match crate::openrouter::load_config() {
                        Ok(config) => this.refresh(config, cx),
                        Err(error) => this.error = Some(format!("{error:#}")),
                    }
                }
                cx.emit(ProvidersChanged);
                cx.notify();
            }));
        }
        subscriptions.push(
            cx.subscribe(&global, |this, editor, _: &ConfigChanged, cx| {
                // More than one editor can flush during close. Read the current
                // snapshot instead of replaying an earlier queued change.
                let config = editor.read(cx).config_snapshot();
                this.refresh(config, cx);
                cx.emit(ProvidersChanged);
            }),
        );
        subscriptions.push(cx.observe(&global, |_, _, cx| cx.notify()));
        let network_checks = if preview {
            NetworkChecks::preview_fixture()
        } else if cfg!(test) {
            crate::providers::network_check::active()
        } else {
            crate::providers::network_check::initialize_runtime_for_config(&config)
        };
        Self {
            preview,
            config,
            keys,
            availability: if preview {
                Provider::ALL.to_vec()
            } else {
                Vec::new()
            },
            microsoft,
            microsoft_dirty: [false; 3],
            microsoft_errors: std::array::from_fn(|_| None),
            upload_limit,
            upload_limit_dirty: false,
            upload_limit_error: None,
            global,
            error,
            network_checks,
            network_checking: false,
            retry_error: None,
            check_error: None,
            network_toggle_focus: cx.focus_handle().tab_stop(true),
            network_check_focus: cx.focus_handle().tab_stop(true),
            encoder: crate::providers::opus::probe(),
            encoder_focus: cx.focus_handle().tab_stop(true),
            _subscriptions: subscriptions,
        }
    }
    pub fn config_snapshot(&self) -> Config {
        self.config.clone()
    }
    /// Read cached UI state only. Unknown or missing keys are unavailable.
    pub fn available_providers(&self, cx: &gpui::App) -> Vec<Provider> {
        self.keys
            .iter()
            .filter_map(|(provider, key)| {
                matches!(
                    key.read(cx).key_status(),
                    Some(KeyStatus::Keychain(_) | KeyStatus::ConfigFile | KeyStatus::Environment)
                )
                .then_some(*provider)
            })
            .collect()
    }

    pub fn has_key_operation(&self, cx: &gpui::App) -> bool {
        self.keys
            .iter()
            .any(|(_, key)| key.read(cx).has_key_operation())
    }
    fn keys_loading(&self, cx: &gpui::App) -> bool {
        self.keys
            .iter()
            .any(|(_, key)| key.read(cx).key_status().is_none())
    }
    fn refresh_network_checks_for_config(&mut self, config: &Config) {
        if !self.preview && !cfg!(test) {
            self.network_checks = NetworkChecks::load_for_config(config);
            crate::providers::network_check::apply_runtime(&self.network_checks);
        }
    }
    pub fn refresh(&mut self, config: Config, cx: &mut Context<Self>) {
        self.config = config.clone();
        self.error = None;
        self.refresh_network_checks_for_config(&config);
        self.load_microsoft(cx);
        self.load_upload_limit(cx);
        self.global
            .update(cx, |view, cx| view.refresh_config(config.clone(), cx));
        for (_, key) in &self.keys {
            key.update(cx, |view, cx| view.refresh_config(config.clone(), cx));
        }
        cx.notify();
    }
    pub fn apply_imported_config(&mut self, config: Config, cx: &mut Context<Self>) {
        self.config = config.clone();
        self.error = None;
        self.retry_error = None;
        self.check_error = None;
        self.refresh_network_checks_for_config(&config);
        self.microsoft_dirty = [false; 3];
        self.microsoft_errors = std::array::from_fn(|_| None);
        self.load_microsoft(cx);
        self.upload_limit_dirty = false;
        self.upload_limit_error = None;
        self.load_upload_limit(cx);
        self.global.update(cx, |view, cx| {
            view.apply_imported_config(config.clone(), cx)
        });
        for (_, key) in &self.keys {
            key.update(cx, |view, cx| {
                view.apply_imported_config(config.clone(), cx)
            });
        }
        cx.emit(ProvidersChanged);
        cx.notify();
    }
    pub fn sync_key_status(
        &mut self,
        provider: Provider,
        status: KeyStatus,
        cx: &mut Context<Self>,
    ) {
        if let Some((_, key)) = self.keys.iter().find(|(id, _)| *id == provider) {
            key.update(cx, |view, cx| view.sync_key_status(status, cx));
        }
        cx.emit(ProvidersChanged);
        cx.notify();
    }
    #[cfg(test)]
    pub(crate) fn stage_connection_and_timeout_drafts(
        &mut self,
        endpoint: &str,
        timeout: &str,
        cx: &mut Context<Self>,
    ) {
        self.microsoft[MicrosoftField::Batch.index()].update(cx, |input, cx| {
            input.set_text(endpoint, cx);
            cx.emit(Changed);
        });
        self.global
            .update(cx, |view, cx| view.stage_attempt_timeout_draft(timeout, cx));
    }

    pub fn finish_editing(&mut self, cx: &mut Context<Self>) {
        for (_, key) in &self.keys {
            key.update(cx, |view, cx| view.finish_editing(cx));
        }
        for field in MicrosoftField::ALL {
            self.save_microsoft(field, cx);
        }
        self.global.update(cx, |view, cx| view.finish_editing(cx));
        self.refresh(self.global.read(cx).config_snapshot(), cx);
    }

    fn load_microsoft(&mut self, cx: &mut Context<Self>) {
        for field in MicrosoftField::ALL {
            if !self.microsoft_dirty[field.index()] {
                let value = field.value(&self.config).to_owned();
                self.microsoft[field.index()].update(cx, |input, cx| input.set_text(value, cx));
            }
        }
    }

    fn load_upload_limit(&mut self, cx: &mut Context<Self>) {
        if !self.upload_limit_dirty {
            let value = self
                .config
                .transcription
                .corporate_upload_limit_kb
                .to_string();
            self.upload_limit
                .update(cx, |input, cx| input.set_text(value, cx));
        }
    }

    fn save_upload_limit(&mut self, cx: &mut Context<Self>) {
        if !self.upload_limit_dirty {
            return;
        }
        let value = self.upload_limit.read(cx).text().trim().to_owned();
        let edit = |base: &Config| {
            let kb: u64 = value
                .parse()
                .map_err(|_| t("Enter a whole number from 1 to 10,000 KB.").to_owned())?;
            if !(crate::openrouter::CORPORATE_UPLOAD_LIMIT_MIN_KB
                ..=crate::openrouter::CORPORATE_UPLOAD_LIMIT_MAX_KB)
                .contains(&kb)
            {
                return Err(t("Enter a whole number from 1 to 10,000 KB.").into());
            }
            let mut config = base.clone();
            config.transcription.corporate_upload_limit_kb = kb;
            Ok::<_, String>(config)
        };
        let saved = if self.preview {
            edit(&self.config)
        } else {
            crate::openrouter::update_config(|base| {
                edit(base).map_err(|error| color_eyre::eyre::eyre!("{error}"))
            })
            .map_err(|error| format!("{error:#}"))
        };
        match saved {
            Ok(config) => {
                self.upload_limit_dirty = false;
                self.upload_limit_error = None;
                self.refresh(config, cx);
                cx.emit(ProvidersChanged);
            }
            Err(error) => {
                self.upload_limit_error = Some(error);
                cx.notify();
            }
        }
    }

    fn save_microsoft(&mut self, field: MicrosoftField, cx: &mut Context<Self>) {
        let index = field.index();
        if !self.microsoft_dirty[index] {
            return;
        }
        let value = self.microsoft[index].read(cx).text().trim().to_owned();
        let edit = |base: &Config| {
            let mut config = base.clone();
            field.set(&mut config, &value);
            config.microsoft.normalize()?;
            Ok::<_, String>(config)
        };
        let saved = if self.preview {
            edit(&self.config)
        } else {
            crate::openrouter::update_config(|base| {
                edit(base).map_err(|error| color_eyre::eyre::eyre!("{error}"))
            })
            .map_err(|error| format!("{error:#}"))
        };
        match saved {
            Ok(config) => {
                self.microsoft_dirty[index] = false;
                self.microsoft_errors[index] = None;
                self.refresh(config, cx);
                cx.emit(ProvidersChanged);
            }
            Err(error) => {
                self.microsoft_errors[index] = Some(error);
                cx.notify();
            }
        }
    }

    fn render_microsoft(&self) -> gpui::Div {
        let fields = [
            (
                MicrosoftField::Batch,
                t("Resource endpoint"),
                t(
                    "One Azure resource and key for recorded audio and streaming; cognitiveservices or services.ai roots are accepted",
                ),
            ),
            (
                MicrosoftField::Streaming,
                t("Foundry Realtime endpoint"),
                t("Used by your existing deployment; clear Deployment to use the shared resource"),
            ),
            (
                MicrosoftField::Deployment,
                t("Deployment"),
                t("Optional Foundry Realtime deployment; leave empty to use Speech streaming"),
            ),
        ];
        div().children(
            fields
                .into_iter()
                .filter(|(field, _, _)| {
                    matches!(field, MicrosoftField::Batch)
                        || !self.config.microsoft.uses_speech_streaming()
                })
                .map(|(field, title, description)| {
                    let index = field.index();
                    div()
                        .child(settings_row(
                            title,
                            description,
                            div()
                                .debug_selector(move || format!("microsoft-connection-{index}"))
                                .w(px(SETTINGS_CONTROL_WIDTH))
                                .flex_none()
                                .child(self.microsoft[index].clone()),
                        ))
                        .children(self.microsoft_errors[index].clone().map(|error| {
                            div()
                                .px_4()
                                .pb_3()
                                .text_size(px(11.0))
                                .text_color(rgb(NEGATIVE))
                                .child(error)
                        }))
                }),
        )
    }

    pub fn network_checks_snapshot(&self) -> NetworkChecks {
        self.network_checks.clone()
    }

    fn toggle_corporate_retry(&mut self, cx: &mut Context<Self>) {
        if self.network_checking {
            return;
        }
        let enabled = !self.config.transcription.corporate_network_retry;
        let edit = |base: &Config| {
            let mut config = base.clone();
            config.transcription.corporate_network_retry = enabled;
            Ok::<_, String>(config)
        };
        let saved = if self.preview {
            edit(&self.config)
        } else {
            crate::openrouter::update_config(|base| {
                edit(base).map_err(|error| color_eyre::eyre::eyre!("{error}"))
            })
            .map_err(|error| format!("{error:#}"))
        };
        match saved {
            Ok(config) => {
                self.retry_error = None;
                self.refresh(config, cx);
                cx.emit(ProvidersChanged);
            }
            Err(error) => {
                self.retry_error = Some(error);
                cx.notify();
            }
        }
    }

    fn check_endpoints(&mut self, cx: &mut Context<Self>) {
        if self.network_checking || self.keys_loading(cx) {
            return;
        }
        if self.preview {
            self.network_checks = NetworkChecks::preview_fixture();
            self.check_error = None;
            cx.emit(ProvidersChanged);
            cx.notify();
            return;
        }
        let providers = self.available_providers(cx);
        if providers.is_empty() {
            self.check_error =
                Some(t("Add a provider key above before checking endpoints.").into());
            cx.notify();
            return;
        }
        self.network_checking = true;
        self.check_error = None;
        cx.notify();
        let config = self.config.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    crate::providers::network_check::check_providers(&config, &providers)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.network_checking = false;
                match result {
                    Ok(checks) => {
                        this.network_checks = checks;
                        this.check_error = None;
                        cx.emit(ProvidersChanged);
                    }
                    Err(error) => this.check_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn provider_status_lines(&self, provider: Provider) -> Vec<(String, bool)> {
        supported_transports(provider)
            .into_iter()
            .map(|transport| {
                let (status, failed) = match self.network_checks.get(provider, transport) {
                    Some(check) if check.outcome == CheckOutcome::Ok => {
                        (tf!("OK · {ms} ms", ms = check.latency_ms), false)
                    }
                    Some(check) => (check.outcome.label().to_owned(), true),
                    None => (t("Not checked").to_owned(), false),
                };
                let age = self
                    .network_checks
                    .get(provider, transport)
                    .map(|check| check_age(check.checked_at_ms));
                let line = match age {
                    Some(age) => format!("{}: {status} · {age}", transport.label()),
                    None => format!("{}: {status}", transport.label()),
                };
                (line, failed)
            })
            .collect()
    }

    fn render_network_section(&self, cx: &mut Context<Self>) -> gpui::Div {
        let enabled = self.config.transcription.corporate_network_retry;
        let busy = self.network_checking;
        let toggle_control = layout_item(div())
            .id("corporate-network-retry")
            .debug_selector(|| "corporate-network-retry".into())
            .track_focus(&self.network_toggle_focus)
            .w(px(SETTINGS_CONTROL_WIDTH))
            .h(px(crate::desktop_ui::CONTROL_HEIGHT))
            .flex_none()
            .flex()
            .items_center()
            .justify_end()
            .rounded_sm()
            .cursor_pointer()
            .when(busy, |control| control.opacity(0.45))
            .hover(|style| style.bg(rgb(SURFACE_HOVER)))
            .focus(|style| style.bg(rgb(SURFACE_HOVER)))
            .child(toggle(if enabled { 1.0 } else { 0.0 }))
            .on_click(cx.listener(|this, _, window, cx| {
                this.network_toggle_focus.focus(window, cx);
                this.toggle_corporate_retry(cx);
            }))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let modifiers = event.keystroke.modifiers;
                if modifiers.platform || modifiers.control || modifiers.alt || event.is_held {
                    return;
                }
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.network_toggle_focus.focus(window, cx);
                    this.toggle_corporate_retry(cx);
                    cx.stop_propagation();
                }
            }));
        let available = self.available_providers(cx);
        let keys_loading = self.keys_loading(cx);
        let can_check = !keys_loading && !available.is_empty() && !busy;
        let check_label = if busy {
            t("Checking endpoints…")
        } else {
            t("Check endpoints")
        };
        let check_control = layout_item(div())
            .flex_none()
            .flex()
            .items_center()
            .justify_end()
            .gap_2()
            .child(
                compact_button(gpui::SharedString::from(check_label))
                    .id("network-check-endpoints")
                    .debug_selector(|| "network-check-endpoints".into())
                    .track_focus(&self.network_check_focus)
                    .focus(|style| style.border_color(rgb(ACCENT)))
                    .flex_none()
                    .border_1()
                    .border_color(rgb(LINE))
                    .when(!can_check, |button| button.opacity(0.45))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.network_check_focus.focus(window, cx);
                        if !this.network_checking
                            && !this.keys_loading(cx)
                            && !this.available_providers(cx).is_empty()
                        {
                            this.check_endpoints(cx);
                        }
                    }))
                    .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                        let modifiers = event.keystroke.modifiers;
                        if modifiers.platform || modifiers.control || modifiers.alt || event.is_held
                        {
                            return;
                        }
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            this.network_check_focus.focus(window, cx);
                            if !this.network_checking
                                && !this.keys_loading(cx)
                                && !this.available_providers(cx).is_empty()
                            {
                                this.check_endpoints(cx);
                            }
                            cx.stop_propagation();
                        }
                    })),
            );
        let row_error = |error: &Option<String>| {
            error.as_ref().map(|error| {
                div()
                    .px(px(16.0))
                    .pb_3()
                    .text_size(px(11.0))
                    .line_height(px(16.0))
                    .text_color(rgb(NEGATIVE))
                    .child(error.clone())
            })
        };
        let toggle_row = div()
            .child(settings_row(
                t("Corporate network retry"),
                t("Uses the last endpoint check to switch transports and retry the working one when the other is blocked."),
                toggle_control,
            ))
            .children(row_error(&self.retry_error));
        let upload_limit_row = div()
            .debug_selector(|| "corporate-upload-limit-row".into())
            .child(settings_row(
                t("Maximum upload size (KB)"),
                t("Largest recorded-upload body while Corporate network retry is on. Larger clips are split into smaller pieces and joined locally. The corporate proxy blocks uploads above 99 KB by default."),
                layout_item(div())
                    .debug_selector(|| "corporate-upload-limit".into())
                    .w(px(SETTINGS_CONTROL_WIDTH))
                    .flex_none()
                    .child(self.upload_limit.clone()),
            ))
            .children(row_error(&self.upload_limit_error));
        let check_row = div()
            .child(settings_row(
                t("Endpoint checks"),
                t("Tests every provider with a saved key using the bundled synthetic clip (about two seconds of audio). Results stay on this computer until you check again or an endpoint changes, and never change your models."),
                check_control,
            ))
            .children(row_error(&self.check_error));
        let mut panel = settings_panel().child(toggle_row);
        if enabled {
            panel = panel.child(upload_limit_row);
        }
        panel = panel.child(check_row);
        if available.is_empty() {
            panel = panel.child(settings_row(
                if keys_loading {
                    t("Loading provider keys…")
                } else {
                    t("No providers to check")
                },
                if keys_loading {
                    ""
                } else {
                    t("Add a provider key above to check its endpoints.")
                },
                div()
                    .w(px(SETTINGS_CONTROL_WIDTH))
                    .h(px(crate::desktop_ui::CONTROL_HEIGHT))
                    .flex_none(),
            ));
        }
        for provider in Provider::ALL {
            if !available.contains(&provider) {
                continue;
            }
            let lines = self.provider_status_lines(provider);
            panel = panel.child(settings_row(
                provider.label(),
                "",
                div()
                    .debug_selector(move || format!("provider-network-status-{}", provider.id()))
                    .w(px(SETTINGS_CONTROL_WIDTH))
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .whitespace_normal()
                    .text_size(px(11.0))
                    .line_height(px(16.0))
                    .children(lines.into_iter().map(|(line, failed)| {
                        div()
                            .text_color(rgb(if failed { NEGATIVE } else { MUTED }))
                            .child(line)
                    })),
            ));
        }
        div()
            .debug_selector(|| "providers-network-checks".into())
            .child(settings_section_label(t("Network compatibility")))
            .child(panel)
    }

    fn render_encoder_section(&self, cx: &mut Context<Self>) -> gpui::Div {
        let (status, unavailable) = match self.encoder {
            Some(backend) => (tf!("Available · {backend}", backend = backend), false),
            None => (t("Unavailable — uploads use WAV").to_owned(), true),
        };
        let control = layout_item(div())
            .w(px(SETTINGS_CONTROL_WIDTH))
            .flex_none()
            .flex()
            .flex_col()
            .items_end()
            .gap_2()
            .child(
                div()
                    .debug_selector(|| "audio-encoder-status".into())
                    .whitespace_normal()
                    .text_size(px(11.0))
                    .line_height(px(16.0))
                    .text_color(rgb(if unavailable { NEGATIVE } else { MUTED }))
                    .child(status),
            )
            .child(
                compact_button(gpui::SharedString::from(t("Test encoder")))
                    .id("test-audio-encoder")
                    .debug_selector(|| "test-audio-encoder".into())
                    .track_focus(&self.encoder_focus)
                    .focus(|style| style.border_color(rgb(ACCENT)))
                    .flex_none()
                    .border_1()
                    .border_color(rgb(LINE))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.encoder_focus.focus(window, cx);
                        this.encoder = crate::providers::opus::probe();
                        cx.notify();
                    }))
                    .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                        let modifiers = event.keystroke.modifiers;
                        if modifiers.platform || modifiers.control || modifiers.alt || event.is_held
                        {
                            return;
                        }
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            this.encoder_focus.focus(window, cx);
                            this.encoder = crate::providers::opus::probe();
                            cx.notify();
                            cx.stop_propagation();
                        }
                    })),
            );
        div()
            .debug_selector(|| "providers-audio-encoder".into())
            .child(settings_section_label(t("Audio encoder")))
            .child(settings_panel().child(settings_row(
                t("Opus encoder"),
                t("Endu encodes Opus internally (AudioToolbox on macOS, libopus elsewhere) and does not require FFmpeg. If the encoder is unavailable, recorded uploads fall back to larger WAV files."),
                control,
            )))
    }

    pub fn close_pickers(&mut self, cx: &mut Context<Self>) {
        self.global.update(cx, |view, cx| view.close_pickers(cx));
    }
}

fn check_age(checked_at_ms: u64) -> String {
    let seconds = crate::events::now_ms().saturating_sub(checked_at_ms) / 1_000;
    match seconds {
        0..=59 => t("now").into(),
        60..=3_599 => tf!("{minutes}m ago", minutes = seconds / 60),
        3_600..=86_399 => tf!("{hours}h ago", hours = seconds / 3_600),
        _ => tf!("{days}d ago", days = seconds / 86_400),
    }
}

impl Render for ProvidersView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let microsoft = div()
            .child(crate::desktop_ui::settings_subsection_label(t(
                "Microsoft Azure Speech",
            )))
            .child(settings_panel().child(self.render_microsoft()))
            .into_any_element();
        let microsoft_errors = self
            .microsoft_errors
            .iter()
            .zip([
                t("Microsoft resource endpoint"),
                t("Microsoft streaming endpoint"),
                t("Microsoft deployment"),
            ])
            .filter_map(|(error, field)| error.as_ref().map(|error| format!("{field}: {error}")))
            .collect();
        let advanced = self.global.update(cx, |view, cx| {
            view.render_advanced(Some(microsoft), microsoft_errors, cx)
        });
        div()
            .debug_selector(|| "providers-credentials-and-limits".into())
            .children(self.error.clone().map(|error| {
                div()
                    .px_1()
                    .py_2()
                    .text_size(px(12.0))
                    .text_color(rgb(NEGATIVE))
                    .child(error)
            }))
            .child(settings_section_label(t("Provider keys")))
            .child(
                div()
                    .px_1()
                    .mb_3()
                    .text_size(px(11.0))
                    .text_color(rgb(MUTED))
                    .child(crate::platform::text::provider_keys_note()),
            )
            .child(settings_panel().children(self.keys.iter().enumerate().map(
                |(index, (_, key))| {
                    div()
                        .debug_selector(move || format!("provider-key-{index}"))
                        .child(key.clone())
                        .when(index + 1 < self.keys.len(), |row| {
                            row.border_b_1().border_color(rgb(LINE))
                        })
                },
            )))
            .child(
                div()
                    .debug_selector(|| "providers-advanced".into())
                    .child(advanced),
            )
            .child(div().pt_4().child(self.render_network_section(cx)))
            .child(div().pt_4().child(self.render_encoder_section(cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct KeyboardFixture(Entity<ProvidersView>);
    impl Render for KeyboardFixture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            // AppWindow provides this same Tab traversal around Providers.
            div()
                .on_key_down(|event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "tab" {
                        if event.keystroke.modifiers.shift {
                            window.focus_prev(cx);
                        } else {
                            window.focus_next(cx);
                        }
                        cx.stop_propagation();
                    }
                })
                .child(self.0.clone())
        }
    }

    #[gpui::test]
    fn network_checks_section_toggles_retry_and_runs_preview_check(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| ProvidersView::new(true, cx));
        cx.simulate_resize(gpui::size(px(760.0), px(3600.0)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("providers-network-checks").is_some());
        assert!(cx.debug_bounds("corporate-network-retry").is_some());
        assert!(cx.debug_bounds("network-check-endpoints").is_some());
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                assert!(!view.config.transcription.corporate_network_retry);
                view.toggle_corporate_retry(cx);
                assert!(view.config.transcription.corporate_network_retry);
                view.toggle_corporate_retry(cx);
                assert!(!view.config.transcription.corporate_network_retry);
                view.network_checks = NetworkChecks::default();
                view.check_endpoints(cx);
                assert!(!view.network_checking);
                assert!(
                    !view.network_checks.checks.is_empty(),
                    "preview check populates offline fixture statuses"
                );
                let lines = view.provider_status_lines(Provider::OpenAi);
                assert_eq!(lines.len(), 2);
                assert!(lines.iter().all(|(line, failed)| {
                    line.contains("Recorded") || line.contains("Live") && !*failed
                }));
                assert!(
                    lines
                        .iter()
                        .any(|(line, failed)| line.contains("Recorded") && !*failed)
                );
                assert!(
                    lines
                        .iter()
                        .any(|(line, failed)| line.contains("Live") && !*failed)
                );
            })
        });
        // Clicking focuses the control and Enter/Space toggle it from the keyboard.
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let toggle = cx.debug_bounds("corporate-network-retry").unwrap();
        cx.simulate_click(toggle.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(view.read(cx).config.transcription.corporate_network_retry);
            assert!(view.read(cx).network_toggle_focus.is_focused(window));
        });
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.run_until_parked();
        cx.update(|_, cx| assert!(!view.read(cx).config.transcription.corporate_network_retry));
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: gpui::Keystroke::parse("space").unwrap(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.run_until_parked();
        cx.update(|_, cx| assert!(view.read(cx).config.transcription.corporate_network_retry));
        // The Check endpoints button is also operable from the keyboard.
        cx.update(|window, cx| {
            let handle = view.read(cx).network_check_focus.clone();
            handle.focus(window, cx);
            view.update(cx, |view, _| view.network_checks = NetworkChecks::default());
        });
        cx.simulate_event(gpui::KeyDownEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("providers-network-checks").is_some());
        cx.update(|window, cx| {
            assert!(!view.read(cx).network_checks.checks.is_empty());
            assert!(view.read(cx).network_check_focus.is_focused(window));
        });
    }

    #[gpui::test]
    fn audio_encoder_section_reports_and_retests_the_builtin_encoder(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, cx| ProvidersView::new(true, cx));
        cx.simulate_resize(gpui::size(px(760.0), px(3600.0)));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(cx.debug_bounds("providers-audio-encoder").is_some());
        assert!(cx.debug_bounds("audio-encoder-status").is_some());
        assert!(cx.debug_bounds("test-audio-encoder").is_some());
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.encoder = None;
                cx.notify();
            })
        });
        cx.run_until_parked();
        let button = cx.debug_bounds("test-audio-encoder").unwrap();
        cx.simulate_click(button.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        cx.update(|window, cx| {
            let view = view.read(cx);
            assert_eq!(view.encoder, crate::providers::opus::probe());
            assert!(view.encoder.is_some());
            assert!(view.encoder_focus.is_focused(window));
        });
    }

    #[gpui::test]
    fn corporate_upload_limit_field_appears_when_enabled_and_saves(cx: &mut gpui::TestAppContext) {
        use gpui::Focusable;
        cx.update(|cx| cx.bind_keys(crate::text_input::key_bindings()));
        let (view, cx) = cx.add_window_view(|_, cx| ProvidersView::new(true, cx));
        cx.simulate_resize(gpui::size(px(760.0), px(3600.0)));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(cx.debug_bounds("corporate-upload-limit").is_none());
        cx.update(|_, cx| {
            assert_eq!(
                view.read(cx).config.transcription.corporate_upload_limit_kb,
                99
            )
        });
        cx.update(|_, cx| view.update(cx, |view, cx| view.toggle_corporate_retry(cx)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("corporate-upload-limit").is_some());
        cx.update(|window, cx| {
            view.read(cx)
                .upload_limit
                .focus_handle(cx)
                .focus(window, cx)
        });
        cx.simulate_keystrokes("cmd-a");
        cx.simulate_input("abc");
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert!(view.read(cx).upload_limit_error.is_some());
            assert_eq!(
                view.read(cx).config.transcription.corporate_upload_limit_kb,
                99
            );
        });
        cx.update(|window, cx| {
            view.read(cx)
                .upload_limit
                .focus_handle(cx)
                .focus(window, cx)
        });
        cx.simulate_keystrokes("cmd-a");
        cx.simulate_input("64");
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();
        cx.update(|_, cx| {
            let view = view.read(cx);
            assert!(view.upload_limit_error.is_none());
            assert!(!view.upload_limit_dirty);
            assert_eq!(view.config.transcription.corporate_upload_limit_kb, 64);
            assert_eq!(view.upload_limit.read(cx).text(), "64");
        });
    }

    #[gpui::test]
    fn microsoft_services_root_in_resource_field_normalizes_on_save(cx: &mut gpui::TestAppContext) {
        use gpui::Focusable;
        cx.update(|cx| cx.bind_keys(crate::text_input::key_bindings()));
        let (view, cx) = cx.add_window_view(|_, cx| ProvidersView::new(true, cx));
        cx.simulate_resize(gpui::size(px(760.0), px(2400.0)));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let header = cx.debug_bounds("openrouter-advanced").unwrap();
        cx.simulate_click(header.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        cx.update(|window, cx| {
            view.read(cx).microsoft[0]
                .focus_handle(cx)
                .focus(window, cx)
        });
        cx.simulate_keystrokes("cmd-a");
        cx.simulate_input("https://mai-publio-centralus.services.ai.azure.com");
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();
        cx.update(|_, cx| {
            let view = view.read(cx);
            assert!(view.microsoft_errors[0].is_none());
            assert_eq!(
                view.config.microsoft.endpoint,
                "https://mai-publio-centralus.cognitiveservices.azure.com"
            );
            assert_eq!(
                view.microsoft[0].read(cx).text(),
                "https://mai-publio-centralus.cognitiveservices.azure.com"
            );
        });
    }

    #[gpui::test]
    fn advanced_opens_and_closes_from_the_keyboard(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.bind_keys(crate::text_input::key_bindings()));
        let (_fixture, cx) =
            cx.add_window_view(|_, cx| KeyboardFixture(cx.new(|cx| ProvidersView::new(true, cx))));
        cx.simulate_resize(gpui::size(px(760.0), px(2400.0)));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let collapsed = cx.debug_bounds("providers-advanced").unwrap();
        // All fixture keys are saved, so Advanced is the first Tab stop.
        cx.update(|window, cx| {
            window.blur(cx);
            window.focus_next(cx);
        });
        for key in ["enter", "space"] {
            cx.simulate_keystrokes(key);
            cx.simulate_event(gpui::KeyUpEvent {
                keystroke: gpui::Keystroke::parse(key).unwrap(),
            });
            cx.run_until_parked();
            let height = cx.debug_bounds("providers-advanced").unwrap().size.height;
            if key == "enter" {
                assert!(height > collapsed.size.height);
            } else {
                assert_eq!(height, collapsed.size.height);
            }
        }
    }

    #[gpui::test]
    fn preview_keys_are_isolated_and_status_sync_targets_one_provider(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, cx| ProvidersView::new(true, cx));
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                assert_eq!(view.keys.len(), Provider::ALL.len());
                assert!(!view.has_key_operation(cx));
                assert_eq!(view.available_providers(cx), Provider::ALL.to_vec());
                view.sync_key_status(Provider::Deepgram, KeyStatus::Missing, cx);
                for (provider, key) in &view.keys {
                    if *provider == Provider::Deepgram {
                        assert_eq!(key.read(cx).key_status(), Some(&KeyStatus::Missing));
                    } else {
                        assert_eq!(
                            key.read(cx).key_status(),
                            Some(&KeyStatus::Keychain("demo".into()))
                        );
                    }
                }
            })
        });
    }

    #[gpui::test]
    fn lookup_notifications_update_availability_without_key_change_events(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::{cell::RefCell, rc::Rc};
        let (view, cx) = cx.add_window_view(|_, cx| ProvidersView::new(true, cx));
        let updates = Rc::new(RefCell::new(Vec::new()));
        let recorded = updates.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&view, move |view, _: &ProvidersChanged, cx| {
                recorded
                    .borrow_mut()
                    .push(view.read(cx).available_providers(cx));
            })
        });
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                for (_, key) in &view.keys {
                    key.update(cx, |key, cx| key.sync_key_status(KeyStatus::Missing, cx));
                }
            })
        });
        cx.run_until_parked();
        assert!(updates.borrow().last().unwrap().is_empty());
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                for (provider, key) in &view.keys {
                    if *provider == Provider::OpenRouter {
                        key.update(cx, |key, cx| key.sync_key_status(KeyStatus::ConfigFile, cx));
                    } else if *provider == Provider::OpenAi {
                        key.update(cx, |key, cx| {
                            key.sync_key_status(KeyStatus::Environment, cx)
                        });
                    }
                }
            })
        });
        cx.run_until_parked();
        assert_eq!(
            updates.borrow().last().unwrap(),
            &[Provider::OpenRouter, Provider::OpenAi]
        );
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.sync_key_status(Provider::OpenAi, KeyStatus::Missing, cx);
            })
        });
        cx.run_until_parked();
        assert_eq!(updates.borrow().last().unwrap(), &[Provider::OpenRouter]);
    }

    #[gpui::test]
    fn advanced_is_collapsed_below_every_provider_key(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| ProvidersView::new(true, cx));
        cx.simulate_resize(gpui::size(px(760.0), px(2400.0)));
        cx.run_until_parked();
        cx.update(|_, cx| assert_eq!(view.read(cx).keys.len(), Provider::ALL.len()));
        let collapsed = cx.debug_bounds("providers-advanced").unwrap();
        let header = cx.debug_bounds("openrouter-advanced").unwrap();
        assert_eq!(Provider::ALL.len(), 8);
        let last_key = cx.debug_bounds("provider-key-7").unwrap();
        assert!(collapsed.top() >= last_key.bottom());
        cx.simulate_click(header.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("providers-advanced").unwrap().size.height > collapsed.size.height);
        let shared = cx.debug_bounds("microsoft-connection-0").unwrap();
        assert_eq!(shared.size.width, px(SETTINGS_CONTROL_WIDTH));
        assert_eq!(shared.size.height, px(crate::desktop_ui::CONTROL_HEIGHT));
        assert!(cx.debug_bounds("microsoft-connection-1").is_none());
        assert!(cx.debug_bounds("microsoft-connection-2").is_none());
        cx.simulate_click(header.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("openrouter-advanced").unwrap().size.height,
            header.size.height,
            "Focusing the disclosure must not replace its typography",
        );
        assert_eq!(
            cx.debug_bounds("advanced-collapsed-feedback")
                .unwrap()
                .size
                .height,
            px(0.0),
        );
        assert_eq!(
            cx.debug_bounds("providers-advanced").unwrap().size.height,
            collapsed.size.height
        );
    }

    #[gpui::test]
    fn global_changes_and_imports_preserve_model_profiles(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| ProvidersView::new(true, cx));
        let mut config = Config::default();
        config.transcription.models = vec!["deepgram::nova-3".into()];
        config.transcription.model_options.insert(
            "deepgram::nova-3".into(),
            crate::providers::ModelOptions {
                language: "pt".into(),
                streaming: true,
                ..Default::default()
            },
        );
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.global.update(cx, |editor, cx| {
                    editor.apply_imported_config(config.clone(), cx);
                    cx.emit(ConfigChanged);
                });
            })
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                assert_eq!(view.config_snapshot(), config);
                assert_eq!(view.global.read(cx).config_snapshot(), config);
                let imported = Config::default();
                view.apply_imported_config(imported.clone(), cx);
                assert_eq!(view.global.read(cx).config_snapshot(), imported);
            })
        });
    }

    #[gpui::test]
    fn microsoft_legacy_connection_edits_validate_on_blur_and_enter_escape_cancels(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::Focusable;
        use std::{cell::RefCell, rc::Rc};
        cx.update(|cx| cx.bind_keys(crate::text_input::key_bindings()));
        let (view, cx) = cx.add_window_view(|_, cx| ProvidersView::new(true, cx));
        cx.simulate_resize(gpui::size(px(760.0), px(2400.0)));
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                let mut config = view.config.clone();
                config.microsoft.streaming_endpoint =
                    "https://endu-preview.services.ai.azure.com".into();
                config.microsoft.deployment = "existing-deployment".into();
                view.refresh(config, cx);
            })
        });
        let changes = Rc::new(RefCell::new(0));
        let recorded = changes.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, _: &ProvidersChanged, _| {
                *recorded.borrow_mut() += 1;
            })
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let header = cx.debug_bounds("openrouter-advanced").unwrap();
        cx.simulate_click(header.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        cx.update(|window, cx| {
            view.read(cx).microsoft[0]
                .focus_handle(cx)
                .focus(window, cx)
        });
        cx.simulate_keystrokes("cmd-a");
        cx.simulate_input("https://edited.cognitiveservices.azure.com");
        cx.update(|_, cx| {
            assert!(
                view.read(cx)
                    .config
                    .microsoft
                    .endpoint
                    .contains("endu-preview")
            )
        });
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert_eq!(
                view.read(cx).config.microsoft.endpoint,
                "https://edited.cognitiveservices.azure.com"
            );
            assert_eq!(
                view.read(cx).global.read(cx).config_snapshot(),
                view.read(cx).config
            );
        });
        assert_eq!(*changes.borrow(), 1);
        cx.update(|window, cx| {
            view.read(cx).microsoft[1]
                .focus_handle(cx)
                .focus(window, cx)
        });
        cx.simulate_keystrokes("cmd-a");
        cx.simulate_input("http://unsafe.services.ai.azure.com");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert!(view.read(cx).microsoft_errors[1].is_some());
            assert!(
                view.read(cx)
                    .config
                    .microsoft
                    .streaming_endpoint
                    .starts_with("https://endu-preview")
            );
            assert_eq!(
                view.read(cx).microsoft[1].read(cx).text(),
                "http://unsafe.services.ai.azure.com"
            );
        });
        assert_eq!(*changes.borrow(), 1);
        cx.update(|window, cx| {
            view.read(cx).microsoft[1]
                .focus_handle(cx)
                .focus(window, cx)
        });
        cx.simulate_keystrokes("escape");
        cx.update(|_, cx| {
            assert!(!view.read(cx).microsoft_dirty[1]);
            assert!(view.read(cx).microsoft_errors[1].is_none());
            assert_eq!(
                view.read(cx).microsoft[1].read(cx).text(),
                view.read(cx).config.microsoft.streaming_endpoint
            );
        });
        cx.update(|window, cx| {
            view.read(cx).microsoft[2]
                .focus_handle(cx)
                .focus(window, cx)
        });
        cx.simulate_keystrokes("cmd-a");
        cx.simulate_input("MAI-Custom-Deployment");
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();
        assert_eq!(*changes.borrow(), 2, "Enter plus blur commits one change");
        cx.update(|_, cx| {
            assert_eq!(
                view.read(cx).config.microsoft.deployment,
                "MAI-Custom-Deployment"
            )
        });
        // Collapsing Advanced is also an edit boundary: do not lose a draft
        // or leave a hidden input focused.
        cx.update(|window, cx| {
            view.read(cx).microsoft[2]
                .focus_handle(cx)
                .focus(window, cx)
        });
        cx.simulate_keystrokes("cmd-a");
        cx.simulate_input("Saved-On-Collapse");
        let header = cx.debug_bounds("openrouter-advanced").unwrap();
        cx.simulate_click(header.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert_eq!(
                view.read(cx).config.microsoft.deployment,
                "Saved-On-Collapse"
            );
            assert!(
                !view.read(cx).microsoft[2]
                    .focus_handle(cx)
                    .is_focused(window)
            );
        });
        assert_eq!(*changes.borrow(), 3);
    }

    #[gpui::test]
    fn microsoft_drafts_survive_refresh_and_flush_but_import_discards_them(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, cx| ProvidersView::new(true, cx));
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.microsoft[0].update(cx, |input, cx| {
                    input.set_text("https://draft.cognitiveservices.azure.com", cx)
                });
                view.microsoft_dirty[0] = true;
                view.microsoft[2].update(cx, |input, cx| input.set_text("Draft-Deployment", cx));
                view.microsoft_dirty[2] = true;
                let mut config = view.config_snapshot();
                config.transcription.attempt_timeout_seconds = 47;
                view.refresh(config, cx);
                assert_eq!(view.microsoft[2].read(cx).text(), "Draft-Deployment");
                view.finish_editing(cx);
                assert_eq!(
                    view.config.microsoft.endpoint,
                    "https://draft.cognitiveservices.azure.com"
                );
                assert_eq!(view.config.microsoft.deployment, "Draft-Deployment");
                assert_eq!(view.config.transcription.attempt_timeout_seconds, 47);
                assert_eq!(view.global.read(cx).config_snapshot(), view.config);
                view.microsoft[2].update(cx, |input, cx| input.set_text("Obsolete-Draft", cx));
                view.microsoft_dirty[2] = true;
                let mut imported = view.config_snapshot();
                imported.microsoft.deployment = "Imported-Local-Connection".into();
                view.apply_imported_config(imported.clone(), cx);
                view.finish_editing(cx);
                assert_eq!(view.config, imported);
                assert_eq!(
                    view.microsoft[2].read(cx).text(),
                    "Imported-Local-Connection"
                );
                assert!(!view.microsoft_dirty.iter().any(|dirty| *dirty));
            })
        });
        cx.run_until_parked();
    }
}

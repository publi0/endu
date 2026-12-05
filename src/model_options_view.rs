//! Per-model options. Profiles stay keyed by provider/model when a model leaves
//! the chain, and every edit rebases its one field onto the latest config.

use crate::desktop_ui::{
    ACCENT, ACCENT_SOFT, DIVIDER, FAINT, LINE, MUTED, NEGATIVE, NUMBER_INPUT_WIDTH, PickerState,
    SETTINGS_CONTROL_WIDTH, SURFACE, SURFACE_HOVER, SURFACE_SELECTED, TEXT, TEXT_SOFT, ThemeColor,
    disclosure_button, layout_item, picker_open_key, picker_popup, rgb, settings_panel,
    settings_row, settings_section_label, toggle,
};
use crate::i18n::t;
use crate::openrouter::{Config, LANGUAGES, catalog, settings_view::ConfigChanged};
use crate::providers::{self, ModelOptions, ModelRef};
use crate::text_input::{Changed, Dismissed, EditFinished, Submitted, TextInput};
use gpui::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, FontWeight, IntoElement, KeyDownEvent,
    MouseDownEvent, Render, Subscription, Window, div, prelude::*, px, rgba,
};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Field {
    Language,
    Streaming,
    Context,
    Temperature,
    SmartFormat,
    Punctuate,
    Numerals,
    NoVerbatim,
}
#[derive(Clone)]
enum Edit {
    Language(String),
    Toggle(Field, bool),
    Context(String),
    Temperature(Option<f32>),
}

pub struct ModelOptionsView {
    config: Config,
    available_providers: Vec<providers::Provider>,
    /// OpenRouter display names, shared with the primary/fallback selectors.
    catalog: Vec<catalog::CatalogModel>,
    preview: bool,
    selected: Option<String>,
    saved: ModelOptions,
    context: Entity<TextInput>,
    temperature: Entity<TextInput>,
    dirty: [bool; 2],
    error: Option<(Field, String)>,
    model_tabs: [FocusHandle; 2],
    language_picker: PickerState,
    open: Option<Field>,
    toggles: [FocusHandle; 5],
    _subscriptions: Vec<Subscription>,
}
impl EventEmitter<ConfigChanged> for ModelOptionsView {}

impl ModelOptionsView {
    pub fn new(config: Config, preview: bool, cx: &mut Context<Self>) -> Self {
        let selected = if preview {
            config.transcription.models.first().cloned()
        } else {
            None
        };
        let saved = selected
            .as_deref()
            .map(|id| providers::options(&config, id))
            .unwrap_or_default();
        let context = cx.new(|cx| {
            TextInput::new(cx, "", &saved.prompt)
                .localized_placeholder(|| t("Optional context for this model"))
                .commit_on_blur()
        });
        let temperature = cx.new(|cx| {
            TextInput::new(cx, "", temperature_text(&saved))
                .localized_placeholder(|| t("Default"))
                .commit_on_blur()
        });
        let mut subscriptions = Vec::new();
        for (index, input) in [context.clone(), temperature.clone()]
            .into_iter()
            .enumerate()
        {
            subscriptions.push(cx.subscribe(&input, move |this, _, _: &Changed, cx| {
                this.dirty[index] = true;
                this.clear_error(text_field(index));
                cx.notify();
            }));
            subscriptions.push(cx.subscribe(&input, move |this, _, _: &Submitted, cx| {
                this.save_text(index, cx);
            }));
            subscriptions.push(cx.subscribe(&input, move |this, _, _: &EditFinished, cx| {
                this.save_text(index, cx);
            }));
            subscriptions.push(cx.subscribe(&input, move |this, _, _: &Dismissed, cx| {
                this.dirty[index] = false;
                this.clear_error(text_field(index));
                this.load_fields(cx);
                cx.notify();
            }));
        }
        Self {
            config,
            available_providers: if preview {
                providers::Provider::ALL.to_vec()
            } else {
                Vec::new()
            },
            catalog: Vec::new(),
            preview,
            selected,
            saved,
            context,
            temperature,
            dirty: [false; 2],
            error: None,
            model_tabs: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
            language_picker: PickerState::new(cx),
            open: None,
            toggles: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
            _subscriptions: subscriptions,
        }
    }

    pub fn catalog(&self) -> &[catalog::CatalogModel] {
        &self.catalog
    }

    pub fn set_catalog(&mut self, models: Vec<catalog::CatalogModel>, cx: &mut Context<Self>) {
        if models != self.catalog {
            self.catalog = models;
            cx.notify();
        }
    }

    fn available_models(&self) -> Vec<String> {
        self.config
            .transcription
            .models
            .iter()
            .filter(|id| {
                self.available_providers
                    .contains(&ModelRef::parse(id).provider)
            })
            .cloned()
            .collect()
    }
    pub fn set_available_providers(
        &mut self,
        mut available: Vec<providers::Provider>,
        cx: &mut Context<Self>,
    ) {
        available.sort();
        available.dedup();
        if available == self.available_providers {
            return;
        }
        self.available_providers = available;
        self.close_pickers(cx);
        self.refresh(self.config.clone(), cx);
    }

    pub fn config_snapshot(&self) -> Config {
        self.config.clone()
    }
    pub fn refresh(&mut self, config: Config, cx: &mut Context<Self>) {
        let eligible: Vec<_> = config
            .transcription
            .models
            .iter()
            .filter(|id| {
                self.available_providers
                    .contains(&ModelRef::parse(id).provider)
            })
            .cloned()
            .collect();
        let selected = self
            .selected
            .as_ref()
            .filter(|id| eligible.contains(id))
            .cloned()
            .or_else(|| eligible.first().cloned());
        let saved = selected
            .as_deref()
            .map(|id| providers::options(&config, id))
            .unwrap_or_default();
        if selected != self.selected {
            self.dirty = [false; 2];
            self.error = None;
        } else {
            if saved.prompt != self.saved.prompt {
                self.dirty[0] = false;
                self.clear_error(Field::Context);
            }
            if saved.temperature != self.saved.temperature {
                self.dirty[1] = false;
                self.clear_error(Field::Temperature);
            }
        }
        self.selected = selected;
        self.saved = saved;
        self.config = config;
        self.load_fields(cx);
        cx.notify();
    }
    pub fn apply_imported_config(&mut self, config: Config, cx: &mut Context<Self>) {
        self.dirty = [false; 2];
        self.error = None;
        self.close_pickers(cx);
        self.refresh(config, cx);
    }
    pub fn close_pickers(&mut self, cx: &mut Context<Self>) {
        self.open = None;
        cx.notify();
    }
    pub fn finish_editing(&mut self, cx: &mut Context<Self>) -> bool {
        let context_saved = self.save_text(0, cx);
        let temperature_saved = self.save_text(1, cx);
        context_saved && temperature_saved
    }
    fn load_fields(&mut self, cx: &mut Context<Self>) {
        if !self.dirty[0] {
            self.context
                .update(cx, |input, cx| input.set_text(&self.saved.prompt, cx));
        }
        if !self.dirty[1] {
            self.temperature.update(cx, |input, cx| {
                input.set_text(temperature_text(&self.saved), cx)
            });
        }
    }
    fn clear_error(&mut self, field: Field) {
        if self
            .error
            .as_ref()
            .is_some_and(|(current, _)| *current == field)
        {
            self.error = None;
        }
    }
    fn save_text(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        if !self.dirty[index] {
            return true;
        }
        let field = text_field(index);
        let edit = if index == 0 {
            Ok(Edit::Context(self.context.read(cx).text().to_owned()))
        } else {
            parse_temperature(self.temperature.read(cx).text()).map(Edit::Temperature)
        };
        let result = match edit {
            Ok(edit) => self.commit(field, edit, cx),
            Err(error) => {
                self.error = Some((field, error));
                cx.notify();
                false
            }
        };
        if result {
            self.dirty[index] = false;
            self.load_fields(cx);
        }
        result
    }
    fn commit(&mut self, field: Field, edit: Edit, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.selected.clone() else {
            return false;
        };
        let apply = |base: &Config| edit_model(base, &id, &edit);
        let result = if self.preview {
            apply(&self.config)
        } else {
            crate::openrouter::update_config(|base| {
                apply(base).map_err(|error| color_eyre::eyre::eyre!("{error}"))
            })
            .map_err(|error| format!("{error:#}"))
        };
        match result {
            Ok(config) => {
                self.saved = providers::options(&config, &id);
                self.config = config;
                self.clear_error(field);
                self.load_fields(cx);
                cx.emit(ConfigChanged);
                cx.notify();
                true
            }
            Err(error) => {
                self.error = Some((field, error));
                cx.notify();
                false
            }
        }
    }
    fn choose_model(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.finish_editing(cx) {
            return;
        }
        let available = self.available_models();
        let Some(id) = available.get(index).cloned() else {
            return;
        };
        self.selected = Some(id.clone());
        self.saved = providers::options(&self.config, &id);
        self.dirty = [false; 2];
        self.error = None;
        self.open = None;
        self.load_fields(cx);
        if available.len() > 1
            && let Some(handle) = self.model_tabs.get(index)
        {
            handle.focus(window, cx);
        }
        cx.notify();
    }
    fn model_tab_keys(
        &mut self,
        index: usize,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.platform
            || event.keystroke.modifiers.control
            || event.keystroke.modifiers.alt
        {
            return;
        }
        let count = self.available_models().len().min(self.model_tabs.len());
        if count <= 1 {
            return;
        }
        let last = count - 1;
        let next = match event.keystroke.key.as_str() {
            "left" | "up" => index.saturating_sub(1),
            "right" | "down" => (index + 1).min(last),
            "home" => 0,
            "end" => last,
            "enter" | "space" => index,
            _ => return,
        };
        self.choose_model(next, window, cx);
        cx.stop_propagation();
    }
    fn toggle_language(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open == Some(Field::Language) {
            self.open = None;
            self.language_picker.trigger.focus(window, cx);
        } else {
            self.open = Some(Field::Language);
            let index = LANGUAGES
                .iter()
                .position(|(code, _)| *code == self.saved.language)
                .unwrap_or(0);
            self.language_picker
                .open(index, LANGUAGES.len(), window, cx);
        }
        cx.notify();
    }
    fn choose_language(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((code, _)) = LANGUAGES.get(index)
            && self.commit(Field::Language, Edit::Language((*code).into()), cx)
        {
            self.open = None;
            self.language_picker.trigger.focus(window, cx);
        }
    }
    fn language_keys(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if self.language_picker.navigate(key, LANGUAGES.len()) {
        } else if matches!(key, "enter" | "space") {
            self.choose_language(self.language_picker.highlight, window, cx);
        } else if matches!(key, "escape" | "tab") {
            self.open = None;
            self.language_picker.close(event, window, cx);
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }
    fn error_note(&self, field: Field) -> Option<AnyElement> {
        self.error
            .as_ref()
            .filter(|(current, _)| *current == field)
            .map(|(_, error)| {
                div()
                    .w_full()
                    .min_w_0()
                    .px_4()
                    .pb_3()
                    .whitespace_normal()
                    .text_size(px(11.0))
                    .text_color(rgb(NEGATIVE))
                    .child(error.clone())
                    .into_any_element()
            })
    }
    fn row(
        &self,
        field: Field,
        title: &'static str,
        detail: &'static str,
        control: AnyElement,
    ) -> AnyElement {
        div()
            .child(settings_row(title, detail, control).border_b_0())
            .when(self.open != Some(field), |row| {
                row.children(self.error_note(field))
            })
            .border_b_1()
            .border_color(rgb(crate::desktop_ui::DIVIDER))
            .into_any_element()
    }
    fn toggle_row(
        &self,
        field: Field,
        index: usize,
        title: &'static str,
        detail: &'static str,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let control = div()
            .id(("model-option-toggle", index))
            .debug_selector(move || format!("model-option-toggle-{index}"))
            .track_focus(&self.toggles[index])
            .w(px(SETTINGS_CONTROL_WIDTH))
            .h(px(crate::desktop_ui::CONTROL_HEIGHT))
            .flex()
            .items_center()
            .justify_end()
            .rounded_sm()
            .cursor_pointer()
            .hover(|style| style.bg(rgb(SURFACE_HOVER)))
            .focus(|style| style.bg(rgb(SURFACE_HOVER)))
            .child(toggle(if enabled { 1.0 } else { 0.0 }))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggles[index].focus(window, cx);
                this.commit(field, Edit::Toggle(field, !enabled), cx);
            }))
            .into_any_element();
        self.row(field, title, detail, control)
    }
    /// A toggle fixed by the model's position or transport: shown inert. A
    /// fallback's saved choice waits for the model to become primary.
    fn disabled_toggle_row(
        &self,
        field: Field,
        title: &'static str,
        detail: &'static str,
        on: bool,
    ) -> AnyElement {
        let control = div()
            .debug_selector(|| "model-option-toggle-disabled".into())
            .w(px(SETTINGS_CONTROL_WIDTH))
            .h(px(crate::desktop_ui::CONTROL_HEIGHT))
            .flex()
            .items_center()
            .justify_end()
            .opacity(0.45)
            .child(toggle(if on { 1.0 } else { 0.0 }))
            .into_any_element();
        self.row(field, title, detail, control)
    }
    fn render_model_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let available = self.available_models();
        let note = || {
            div()
                .w_full()
                .min_w_0()
                .whitespace_normal()
                .text_size(px(11.0))
                .text_color(rgb(MUTED))
                .child(t(
                    "Options are remembered for each model, including after removal from the chain.",
                ))
        };
        match available.as_slice() {
            [] => div()
                .w_full()
                .px_4()
                .py_3()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(TEXT_SOFT))
                        .child(t("No model with a configured provider")),
                )
                .child(note())
                .into_any_element(),
            [only] => {
                let role = slot_label(&self.config, only);
                div()
                    .debug_selector(|| "model-options-solo-header".into())
                    .w_full()
                    .px_4()
                    .py_3()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .border_b_1()
                    .border_color(rgb(DIVIDER))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_none()
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(ACCENT_SOFT))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(ACCENT))
                                    .child(role),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT))
                                    .child(catalog::selector_label(only, &self.catalog)),
                            ),
                    )
                    .child(note())
                    .into_any_element()
            }
            many => {
                let tabs =
                    many.iter()
                        .take(self.model_tabs.len())
                        .enumerate()
                        .map(|(index, id)| {
                            let active = self.selected.as_deref() == Some(id.as_str());
                            let role = slot_label(&self.config, id);
                            let name = catalog::label(id, &self.catalog);
                            layout_item(div())
                                .id(("model-options-tab", index))
                                .debug_selector(move || format!("model-options-tab-{index}"))
                                .track_focus(&self.model_tabs[index].clone().tab_stop(active))
                                .flex_1()
                                .min_w_0()
                                .h(px(crate::desktop_ui::CONTROL_HEIGHT))
                                .px_3()
                                .flex()
                                .items_center()
                                .justify_center()
                                .gap_2()
                                .rounded(px(5.0))
                                .border_1()
                                .border_color(rgba(0x00000000))
                                .cursor_pointer()
                                .when(active, |tab| tab.bg(rgb(ACCENT_SOFT)))
                                .when(!active, |tab| {
                                    tab.hover(|tab| tab.bg(rgb(ThemeColor::SegmentedItemHover)))
                                })
                                .focus(|tab| tab.border_color(rgb(ACCENT)))
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if active { rgb(ACCENT) } else { rgb(MUTED) })
                                        .child(role),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(px(11.0))
                                        .text_color(rgb(FAINT))
                                        .child("·"),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(12.0))
                                        .font_weight(if active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(if active { rgb(TEXT) } else { rgb(TEXT_SOFT) })
                                        .child(name),
                                )
                                .on_click(cx.listener(move |this, event, window, cx| {
                                    if matches!(event, gpui::ClickEvent::Mouse(_)) {
                                        this.choose_model(index, window, cx);
                                    }
                                }))
                                .on_key_down(cx.listener(move |this, event, window, cx| {
                                    this.model_tab_keys(index, event, window, cx);
                                }))
                        });
                div()
                    .debug_selector(|| "model-options-switcher".into())
                    .w_full()
                    .px_4()
                    .py_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .border_b_1()
                    .border_color(rgb(DIVIDER))
                    .child(
                        div()
                            .w_full()
                            .p(px(3.0))
                            .flex()
                            .items_center()
                            .gap(px(3.0))
                            .rounded(px(7.0))
                            .border_1()
                            .border_color(rgb(ThemeColor::Track))
                            .bg(rgb(ThemeColor::Track))
                            .children(tabs),
                    )
                    .child(note())
                    .into_any_element()
            }
        }
    }
    fn render_language(&self, cx: &mut Context<Self>) -> AnyElement {
        let menu = (self.open == Some(Field::Language)).then(|| {
            menu_frame("provider-language-menu")
                .track_focus(&self.language_picker.menu)
                .on_key_down(cx.listener(Self::language_keys))
                .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                    this.open = None;
                    cx.notify();
                }))
                .child(
                    div()
                        .id("provider-language-choices")
                        .max_h(px(240.0))
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&self.language_picker.scroll)
                        .children(LANGUAGES.iter().enumerate().map(|(index, (_, name))| {
                            choice(t(name).into(), index == self.language_picker.highlight)
                                .id(("provider-language-choice", index))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.choose_language(index, window, cx)
                                }))
                        })),
                )
                .children(self.error_note(Field::Language))
                .into_any_element()
        });
        div()
            .relative()
            .flex_none()
            .child(
                disclosure_button(crate::openrouter::language_label(&self.saved.language))
                    .id("provider-model-language")
                    .track_focus(&self.language_picker.trigger)
                    .focus(|style| style.border_color(rgb(ACCENT)))
                    .on_click(cx.listener(|this, event, window, cx| {
                        if matches!(event, gpui::ClickEvent::Mouse(_)) {
                            this.toggle_language(window, cx);
                        }
                    }))
                    .on_key_down(cx.listener(|this, event, window, cx| {
                        if picker_open_key(event) {
                            this.toggle_language(window, cx);
                            cx.stop_propagation();
                        }
                    })),
            )
            .children(menu.map(picker_popup))
            .into_any_element()
    }
}

impl Render for ModelOptionsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut panel = settings_panel().child(self.render_model_header(cx));
        if let Some(id) = &self.selected {
            let caps = ModelRef::parse(id).capabilities();
            panel = panel.child(self.row(
                Field::Language,
                t("Language"),
                t("Spoken-language hint for this model"),
                self.render_language(cx),
            ));
            if caps.streaming {
                panel = panel.child(match streaming_control(&self.config, id) {
                    StreamingControl::AlwaysLive => self.disabled_toggle_row(
                        Field::Streaming,
                        t("Streaming"),
                        t("This model only works live, so it always streams and can only be the primary model."),
                        true,
                    ),
                    StreamingControl::Fallback => self.disabled_toggle_row(
                        Field::Streaming,
                        t("Streaming"),
                        t("Only the primary model streams while you record. As a fallback, this model receives the finished recording in a single upload."),
                        false,
                    ),
                    StreamingControl::Choice => self.toggle_row(
                        Field::Streaming,
                        0,
                        t("Streaming"),
                        t("Transcribe while recording. Silence trimming applies only to recorded-audio requests."),
                        self.saved.streaming,
                        cx,
                    ),
                });
            }
            if caps.prompt {
                panel = panel.child(
                    self.row(
                        Field::Context,
                        t("Context"),
                        t("Optional instructions or context supported by this model"),
                        div()
                            .debug_selector(|| "model-options-context".into())
                            .w(px(SETTINGS_CONTROL_WIDTH))
                            .child(self.context.clone())
                            .into_any_element(),
                    ),
                );
            }
            if caps.temperature {
                panel = panel.child(
                    self.row(
                        Field::Temperature,
                        t("Temperature"),
                        t("0 to 1; leave empty to use the provider default"),
                        div()
                            .w(px(NUMBER_INPUT_WIDTH))
                            .child(self.temperature.clone())
                            .into_any_element(),
                    ),
                );
            }
            if caps.formatting {
                let google = ModelRef::parse(id).provider == providers::Provider::Google;
                panel = panel.child(self.toggle_row(
                    Field::SmartFormat,
                    1,
                    if google {
                        t("Smart transcription")
                    } else {
                        t("Smart formatting")
                    },
                    formatting_description(ModelRef::parse(id).provider),
                    self.saved.smart_format,
                    cx,
                ));
            }
            if caps.punctuate {
                panel = panel.child(self.toggle_row(
                    Field::Punctuate,
                    2,
                    t("Punctuation"),
                    t("Ask the provider to add punctuation"),
                    self.saved.punctuate,
                    cx,
                ));
            }
            if caps.numerals {
                panel = panel.child(self.toggle_row(
                    Field::Numerals,
                    3,
                    t("Numerals"),
                    t("Ask the provider to render numbers as digits"),
                    self.saved.numerals,
                    cx,
                ));
            }
            if caps.no_verbatim {
                panel = panel.child(self.toggle_row(
                    Field::NoVerbatim,
                    4,
                    t("Clean transcription"),
                    t("Use this model's non-verbatim transcription option"),
                    self.saved.no_verbatim,
                    cx,
                ));
            }
        }
        div()
            .on_key_down(|event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "tab" {
                    if event.keystroke.modifiers.shift {
                        window.focus_prev(cx);
                    } else {
                        window.focus_next(cx);
                    }
                    cx.stop_propagation();
                }
            })
            .child(settings_section_label(t("Model options")))
            .child(panel)
    }
}

fn slot_label(config: &Config, id: &str) -> &'static str {
    match config
        .transcription
        .models
        .iter()
        .position(|model| model == id)
    {
        Some(0) => t("Primary"),
        _ => t("Fallback"),
    }
}

/// How the Streaming option behaves for a model that can stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StreamingControl {
    /// The primary model with an upload transport: streaming is a choice.
    Choice,
    /// A live-only model, which can only be the primary: always on.
    AlwaysLive,
    /// Only the primary streams while recording; fallbacks get the finished
    /// recording in one upload, so the option does not apply.
    Fallback,
}

fn streaming_control(config: &Config, id: &str) -> StreamingControl {
    if providers::is_realtime_only(id) {
        StreamingControl::AlwaysLive
    } else if config
        .transcription
        .models
        .iter()
        .position(|model| model == id)
        .is_some_and(|slot| slot > 0)
    {
        StreamingControl::Fallback
    } else {
        StreamingControl::Choice
    }
}

fn formatting_description(provider: providers::Provider) -> &'static str {
    if provider == providers::Provider::Google {
        t("Remove fillers and repetitions and format the transcript together")
    } else {
        t("Let the provider format dates, amounts and similar expressions")
    }
}

fn text_field(index: usize) -> Field {
    if index == 0 {
        Field::Context
    } else {
        Field::Temperature
    }
}
fn temperature_text(options: &ModelOptions) -> String {
    options
        .temperature
        .map(|v| v.to_string())
        .unwrap_or_default()
}
fn parse_temperature(text: &str) -> Result<Option<f32>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    text.trim()
        .replace(',', ".")
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
        .map(Some)
        .ok_or_else(|| t("Temperature must be between 0 and 1.").into())
}
fn edit_model(base: &Config, id: &str, edit: &Edit) -> Result<Config, String> {
    let model = ModelRef::parse(id);
    let caps = model.capabilities();
    let mut options = providers::options(base, id);
    match edit {
        Edit::Language(value) => options.language.clone_from(value),
        Edit::Context(value) if caps.prompt => options.prompt.clone_from(value),
        Edit::Temperature(value) if caps.temperature => options.temperature = *value,
        Edit::Toggle(Field::Streaming, value) if caps.streaming => options.streaming = *value,
        Edit::Toggle(Field::SmartFormat, value) if caps.formatting => options.smart_format = *value,
        Edit::Toggle(Field::Punctuate, value) if caps.punctuate => options.punctuate = *value,
        Edit::Toggle(Field::Numerals, value) if caps.numerals => options.numerals = *value,
        Edit::Toggle(Field::NoVerbatim, value) if caps.no_verbatim => options.no_verbatim = *value,
        _ => return Err(t("This model does not support that option.").into()),
    }
    options.validate()?;
    let mut config = base.clone();
    config
        .transcription
        .model_options
        .insert(model.key(), options);
    providers::validate_profiles(&config.transcription.model_options)?;
    Ok(config)
}
fn menu_frame(id: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .w(px(SETTINGS_CONTROL_WIDTH))
        .max_h(px(320.0))
        .p_2()
        .flex()
        .flex_col()
        .rounded_md()
        .border_1()
        .border_color(rgb(LINE))
        .bg(rgb(SURFACE))
        .shadow_lg()
        .occlude()
}
fn choice(label: String, active: bool) -> gpui::Div {
    crate::desktop_ui::layout_item(div())
        .min_h(px(crate::desktop_ui::CONTROL_HEIGHT))
        .px_3()
        .py_2()
        .text_size(px(12.0))
        .text_color(rgb(TEXT_SOFT))
        .when(active, |row| row.bg(rgb(SURFACE_SELECTED)))
        .hover(|row| row.bg(rgb(SURFACE_HOVER)))
        .child(div().w_full().min_w_0().whitespace_normal().child(label))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Focusable;

    #[gpui::test]
    fn provider_formatting_controls_follow_each_capability(cx: &mut gpui::TestAppContext) {
        let mut config = Config::default();
        let google = providers::native_models()
            .iter()
            .find(|model| model.provider == providers::Provider::Google)
            .unwrap();
        config.transcription.models = vec![format!("google::{}", google.id)];
        let (view, cx) = cx.add_window_view(|_, cx| ModelOptionsView::new(config, true, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("model-option-toggle-1").is_some());
        assert!(cx.debug_bounds("model-option-toggle-2").is_none());
        assert!(cx.debug_bounds("model-option-toggle-3").is_none());
        assert!(cx.debug_bounds("model-option-toggle-4").is_none());
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                assert!(
                    edit_model(
                        &view.config,
                        view.selected.as_deref().unwrap(),
                        &Edit::Toggle(Field::Punctuate, true)
                    )
                    .is_err()
                );
                let mut config = view.config_snapshot();
                config.transcription.models = vec!["grok::grok-voice-transcribe-2.0".into()];
                view.refresh(config, cx);
            })
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("model-option-toggle-1").is_some());
        assert!(cx.debug_bounds("model-option-toggle-2").is_none());
        assert!(cx.debug_bounds("model-option-toggle-3").is_none());
        assert!(cx.debug_bounds("model-option-toggle-4").is_some());
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                let mut config = view.config_snapshot();
                config.transcription.models = vec!["deepgram::nova-3".into()];
                view.refresh(config, cx);
            })
        });
        cx.run_until_parked();
        for selector in [
            "model-option-toggle-1",
            "model-option-toggle-2",
            "model-option-toggle-3",
        ] {
            assert!(cx.debug_bounds(selector).is_some());
        }
    }

    #[test]
    fn streaming_is_fixed_for_live_only_primaries_and_for_fallbacks() {
        let mut config = Config::default();
        config.transcription.models = vec![
            "elevenlabs::scribe_v2_realtime".into(),
            "grok::grok-voice-transcribe-2.0".into(),
        ];
        assert_eq!(
            streaming_control(&config, "elevenlabs::scribe_v2_realtime"),
            StreamingControl::AlwaysLive
        );
        assert_eq!(
            streaming_control(&config, "grok::grok-voice-transcribe-2.0"),
            StreamingControl::Fallback
        );
        config.transcription.models = vec!["grok::grok-voice-transcribe-2.0".into()];
        assert_eq!(
            streaming_control(&config, "grok::grok-voice-transcribe-2.0"),
            StreamingControl::Choice
        );
    }

    #[gpui::test]
    fn a_fixed_streaming_option_has_no_interactive_toggle(cx: &mut gpui::TestAppContext) {
        let mut config = Config::default();
        config.transcription.models = vec!["elevenlabs::scribe_v2_realtime".into()];
        let (_view, cx) = cx.add_window_view(|_, cx| ModelOptionsView::new(config, true, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("model-option-toggle-0").is_none());
        assert!(cx.debug_bounds("model-option-toggle-disabled").is_some());
    }

    fn fixture() -> Config {
        let mut config = Config::default();
        config.transcription.models =
            vec!["openai::gpt-transcribe".into(), "deepgram::nova-3".into()];
        config.transcription.model_options.insert(
            "openai::gpt-transcribe".into(),
            ModelOptions {
                prompt: "Original context".into(),
                temperature: Some(0.2),
                ..ModelOptions::default()
            },
        );
        config.transcription.model_options.insert(
            "deepgram::nova-3".into(),
            ModelOptions {
                language: "pt".into(),
                streaming: true,
                ..ModelOptions::default()
            },
        );
        config
    }

    #[gpui::test]
    fn unknown_credentials_do_not_expose_a_model_before_first_refresh(
        cx: &mut gpui::TestAppContext,
    ) {
        let original = fixture();
        let (view, cx) =
            cx.add_window_view(|_, cx| ModelOptionsView::new(original.clone(), false, cx));
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.set_available_providers(Vec::new(), cx);
                assert!(view.selected.is_none());
                assert!(view.available_models().is_empty());
                assert_eq!(view.config_snapshot(), original);
                view.set_available_providers(vec![providers::Provider::OpenAi], cx);
                assert_eq!(view.selected.as_deref(), Some("openai::gpt-transcribe"));
                assert_eq!(view.saved.prompt, "Original context");
            })
        });
    }

    #[gpui::test]
    fn options_picker_filters_credentials_without_deleting_profiles(cx: &mut gpui::TestAppContext) {
        let original = fixture();
        let (view, cx) =
            cx.add_window_view(|_, cx| ModelOptionsView::new(original.clone(), true, cx));
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_available_providers(vec![providers::Provider::Deepgram], cx);
                assert_eq!(view.available_models(), vec!["deepgram::nova-3"]);
                assert_eq!(view.selected.as_deref(), Some("deepgram::nova-3"));
                view.choose_model(0, window, cx);
                assert_eq!(view.selected.as_deref(), Some("deepgram::nova-3"));
                view.set_available_providers(Vec::new(), cx);
                assert!(view.selected.is_none());
                assert!(view.available_models().is_empty());
                assert_eq!(view.config_snapshot(), original);
                view.set_available_providers(vec![providers::Provider::OpenAi], cx);
                assert_eq!(view.selected.as_deref(), Some("openai::gpt-transcribe"));
                assert_eq!(view.saved.prompt, "Original context");
            })
        });
    }

    #[test]
    fn edits_are_scoped_to_one_profile_and_capability() {
        let base = fixture();
        let edited = edit_model(
            &base,
            "openai::gpt-transcribe",
            &Edit::Context("New context".into()),
        )
        .unwrap();
        assert_eq!(edited.transcription.models, base.transcription.models);
        assert_eq!(
            providers::options(&edited, "deepgram::nova-3"),
            providers::options(&base, "deepgram::nova-3")
        );
        assert!(
            edit_model(
                &base,
                "deepgram::nova-3",
                &Edit::Context("Unsupported".into())
            )
            .is_err()
        );
        let enabled = edit_model(
            &base,
            "deepgram::nova-3",
            &Edit::Toggle(Field::Streaming, true),
        )
        .unwrap();
        assert!(providers::options(&enabled, "deepgram::nova-3").streaming);
        assert_eq!(parse_temperature(" ").unwrap(), None);
        assert_eq!(parse_temperature("0,5").unwrap(), Some(0.5));
        assert!(parse_temperature("NaN").is_err());
    }

    #[gpui::test]
    fn context_saves_on_blur_and_model_switches_keep_independent_profiles(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| cx.bind_keys(crate::text_input::key_bindings()));
        let (view, cx) = cx.add_window_view(|_, cx| ModelOptionsView::new(fixture(), true, cx));
        // GPUI intentionally omits focus paths for an inactive native window.
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, cx| view.read(cx).context.focus_handle(cx).focus(window, cx));
        cx.simulate_keystrokes(crate::text_input::SELECT_ALL_KEYSTROKE);
        cx.simulate_input("Updated context");
        cx.update(|_, cx| {
            assert_eq!(view.read(cx).context.read(cx).text(), "Updated context");
            assert!(view.read(cx).context.read(cx).has_pending_edit());
            assert_eq!(
                providers::options(&view.read(cx).config, "openai::gpt-transcribe").prompt,
                "Original context"
            )
        });
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert_eq!(
                    providers::options(&view.config, "openai::gpt-transcribe").prompt,
                    "Updated context"
                );
                view.choose_model(1, window, cx);
                assert_eq!(view.saved.language, "pt");
                assert!(view.saved.streaming);
                view.choose_language(2, window, cx);
                assert_eq!(
                    providers::options(&view.config, "deepgram::nova-3").language,
                    LANGUAGES[2].0
                );
                view.choose_model(0, window, cx);
                assert_eq!(view.context.read(cx).text(), "Updated context");
            })
        });
    }

    #[gpui::test]
    fn escaping_a_numeric_draft_cancels_it_and_tabs_switch_models_by_keyboard(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| cx.bind_keys(crate::text_input::key_bindings()));
        let (view, cx) = cx.add_window_view(|_, cx| ModelOptionsView::new(fixture(), true, cx));
        cx.update(|window, cx| view.read(cx).temperature.focus_handle(cx).focus(window, cx));
        cx.simulate_keystrokes(crate::text_input::SELECT_ALL_KEYSTROKE);
        cx.simulate_input("0.");
        cx.simulate_keystrokes("escape");
        cx.update(|window, cx| {
            assert_eq!(view.read(cx).temperature.read(cx).text(), "0.2");
            assert_eq!(view.read(cx).saved.temperature, Some(0.2));
            view.read(cx).model_tabs[0].clone().focus(window, cx);
        });
        cx.simulate_keystrokes("right");
        cx.update(|window, cx| {
            assert_eq!(view.read(cx).selected.as_deref(), Some("deepgram::nova-3"));
            assert!(view.read(cx).model_tabs[1].is_focused(window));
        });
        cx.simulate_keystrokes("left");
        cx.update(|window, cx| {
            assert_eq!(
                view.read(cx).selected.as_deref(),
                Some("openai::gpt-transcribe")
            );
            assert!(view.read(cx).model_tabs[0].is_focused(window));
        });
    }

    #[gpui::test]
    fn segmented_switcher_renders_for_two_models_and_hides_for_one(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| ModelOptionsView::new(fixture(), true, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("model-options-switcher").is_some());
        assert!(cx.debug_bounds("model-options-tab-0").is_some());
        assert!(cx.debug_bounds("model-options-tab-1").is_some());
        assert!(cx.debug_bounds("model-options-solo-header").is_none());

        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                let mut config = view.config_snapshot();
                config.transcription.models.truncate(1);
                view.refresh(config, cx);
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("model-options-solo-header").is_some());
        assert!(cx.debug_bounds("model-options-switcher").is_none());
        assert!(cx.debug_bounds("model-options-tab-0").is_none());
        assert!(cx.debug_bounds("model-options-tab-1").is_none());
    }

    #[gpui::test]
    fn unrelated_config_refresh_preserves_draft_but_import_replaces_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, cx| ModelOptionsView::new(fixture(), true, cx));
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.context
                    .update(cx, |input, cx| input.set_text("Draft", cx));
                view.dirty[0] = true;
                let mut config = view.config.clone();
                config
                    .transcription
                    .model_options
                    .get_mut("openai::gpt-transcribe")
                    .unwrap()
                    .language = "pt".into();
                view.refresh(config.clone(), cx);
                assert_eq!(view.context.read(cx).text(), "Draft");
                view.apply_imported_config(config, cx);
                assert_eq!(view.context.read(cx).text(), "Original context");
                assert!(!view.dirty[0]);
            })
        });
    }
}

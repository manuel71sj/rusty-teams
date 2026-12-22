use app_base::translation::TranslationProviderSettings;
use app_base::ui_locale::tr_with;
use gpui_kit::component::input::{Input, InputContentType, InputEvent, InputState};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use state::notice::errors::localize_agent_message;

use crate::app_state::AppState;
use crate::i18n::tr;
use crate::theme;
use crate::views::settings_rows::{
    SELECT_WIDTH, control_row, menu_select, stacked_field, text_button,
};

const SCROLL_MENU_AFTER: usize = 10;
const MENU_MAX_HEIGHT: f32 = 320.;

pub struct TranslationProviderForm {
    app: Entity<AppState>,
    base_url: Entity<InputState>,
    api_key: Entity<InputState>,
    model: Entity<InputState>,
    models: Vec<String>,
    fetching: bool,
    probe_status: Option<Result<String, String>>,
    saving: bool,
    _subscriptions: [Subscription; 2],
}

impl TranslationProviderForm {
    pub fn new(app: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = app.read(cx).translation.provider_settings.clone();
        let base_url =
            cx.new(|cx| InputState::new(window, cx).placeholder("http://localhost:11434/v1"));
        if !settings.base_url.is_empty() {
            let text = settings.base_url.clone();
            base_url.update(cx, |input, cx| input.set_value(text, window, cx));
        }
        let api_key = cx.new(|cx| InputState::new(window, cx));
        api_key.update(cx, |input, cx| {
            input.toggle_masked(window, cx);
            if settings.api_key_id.is_some() {
                input.set_placeholder(tr("settings.general.translation_api_key_kept"), window, cx);
            }
        });
        let model = cx.new(|cx| InputState::new(window, cx).placeholder("llama3.2"));
        if !settings.model.is_empty() {
            let text = settings.model.clone();
            model.update(cx, |input, cx| input.set_value(text, window, cx));
        }
        let _subscriptions = [
            cx.subscribe(&base_url, |form, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    form.models.clear();
                    form.probe_status = None;
                    cx.notify();
                }
            }),
            cx.subscribe(&api_key, |form, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    form.models.clear();
                    form.probe_status = None;
                    cx.notify();
                }
            }),
        ];
        TranslationProviderForm {
            app,
            base_url,
            api_key,
            model,
            models: Vec::new(),
            fetching: false,
            probe_status: None,
            saving: false,
            _subscriptions,
        }
    }

    fn set_model(&mut self, model: String, window: &mut Window, cx: &mut Context<Self>) {
        self.model
            .update(cx, |input, cx| input.set_value(model, window, cx));
        cx.notify();
    }

    fn fetch_models(&mut self, cx: &mut Context<Self>) {
        if self.fetching {
            return;
        }
        let typed_url = self.base_url.read(cx).value().to_string();
        let base_url = match TranslationProviderSettings::validate_base_url(&typed_url) {
            Ok(url) => url,
            Err(error) => {
                self.probe_status = Some(Err(error));
                cx.notify();
                return;
            }
        };
        let typed_key = self.api_key.read(cx).value().trim().to_owned();
        let requested_base_url = base_url.clone();
        let requested_key_input = typed_key.clone();
        let state = self.app.read(cx);
        let saved = &state.translation.provider_settings;
        let saved_url = saved.base_url.trim().trim_end_matches('/');
        let saved_key_id = (base_url == saved_url)
            .then(|| saved.api_key_id.clone())
            .flatten();
        let teams_account = state.account.clone();
        self.fetching = true;
        self.probe_status = None;
        cx.notify();
        let receiver = crate::runtime::spawn(async move {
            let api_key = if !typed_key.is_empty() {
                typed_key
            } else if let Some(key_id) = saved_key_id.as_deref() {
                state::translation_openai_key::load_required_api_key(&teams_account, key_id).await?
            } else {
                String::new()
            };
            let profile = agents::AgentProfile {
                backend: agents::AgentBackend::OpenAi {
                    base_url,
                    model: String::new(),
                    api_key,
                },
                ..agents::AgentProfile::default()
            };
            agents::list_models(&profile).await
        });
        cx.spawn(async move |form, cx| {
            let result = receiver
                .await
                .unwrap_or_else(|_| Err(tr("state.cancelled")));
            form.update(cx, |form, cx| {
                form.fetching = false;
                let current_base_url = form
                    .base_url
                    .read(cx)
                    .value()
                    .trim()
                    .trim_end_matches('/')
                    .to_owned();
                let current_key_input = form.api_key.read(cx).value().trim().to_owned();
                if current_base_url != requested_base_url
                    || current_key_input != requested_key_input
                {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(names) => {
                        let count = names.len();
                        form.models = names;
                        let summary = if count == 1 {
                            tr("agents.settings.models_one")
                        } else {
                            tr_with(
                                "agents.settings.models_many",
                                &[("count", &count.to_string())],
                            )
                        };
                        form.probe_status = Some(Ok(summary));
                    }
                    Err(error) => {
                        form.models.clear();
                        form.probe_status = Some(Err(localize_agent_message(&error)));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn clear_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let receiver = self
            .app
            .update(cx, |state, cx| state.clear_openai_translation_key(cx));
        let api_key_field = self.api_key.clone();
        self.saving = true;
        cx.notify();
        cx.spawn_in(window, async move |form, cx| {
            let result = receiver.await;
            form.update_in(cx, |form, window, cx| {
                form.saving = false;
                if matches!(result, Ok(Ok(()))) {
                    api_key_field.update(cx, |input, cx| {
                        input.set_value("", window, cx);
                        input.set_placeholder("", window, cx);
                    });
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let base_url = self.base_url.read(cx).value().to_string();
        let model = self.model.read(cx).value().to_string();
        let typed_key = self.api_key.read(cx).value().to_string();
        let key_submitted = !typed_key.trim().is_empty();
        let receiver = self.app.update(cx, |state, cx| {
            state.save_openai_translation_config(base_url, model, typed_key, cx)
        });
        let api_key_field = self.api_key.clone();
        self.saving = true;
        cx.notify();
        cx.spawn_in(window, async move |form, cx| {
            let result = receiver.await;
            form.update_in(cx, |form, window, cx| {
                form.saving = false;
                if let Ok(Ok(has_key)) = result {
                    api_key_field.update(cx, |input, cx| {
                        if key_submitted {
                            input.set_value("", window, cx);
                        }
                        input.set_placeholder(
                            if has_key {
                                tr("settings.general.translation_api_key_kept")
                            } else {
                                String::new()
                            },
                            window,
                            cx,
                        );
                    });
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for TranslationProviderForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let has_api_key = self
            .app
            .read(cx)
            .translation
            .provider_settings
            .api_key_id
            .is_some();
        let current_model = self.model.read(cx).value().trim().to_owned();
        let model_label = if current_model.is_empty() {
            tr("settings.general.translation_choose_model")
        } else {
            current_model.clone()
        };
        let probe_line = if self.fetching {
            Some((tr("agents.settings.loading_models"), theme::text_muted()))
        } else {
            self.probe_status.as_ref().map(|status| match status {
                Ok(msg) => (msg.clone(), theme::green()),
                Err(err) => (err.clone(), theme::red_soft()),
            })
        };
        let clear = cx.entity().clone();
        let fetch = cx.entity().clone();
        let save = cx.entity().clone();
        let pick_form = cx.entity().clone();
        let models = self.models.clone();
        v_flex()
            .w_full()
            .gap(px(4.))
            .child(stacked_field(
                tr("settings.general.translation_base_url"),
                tr("settings.general.translation_base_url_detail"),
                Input::new(&self.base_url),
            ))
            .child(stacked_field(
                tr("settings.general.translation_api_key"),
                tr("settings.general.translation_api_key_detail"),
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div().flex_1().min_w(px(0.)).child(
                            Input::new(&self.api_key)
                                .content_type(InputContentType::Password)
                                .mask_toggle(),
                        ),
                    )
                    .when(has_api_key, |row| {
                        row.child(
                            text_button(
                                "settings-translation-clear-key",
                                tr("settings.general.translation_api_key_clear"),
                            )
                            .on_click(move |_, window, cx| {
                                clear.update(cx, |form, cx| form.clear_key(window, cx))
                            }),
                        )
                    }),
            ))
            .child(stacked_field(
                tr("settings.general.translation_model"),
                tr("settings.general.translation_model_hint"),
                v_flex()
                    .w_full()
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .w_full()
                            .gap(px(8.))
                            .items_center()
                            .child(div().flex_1().min_w(px(0.)).child(Input::new(&self.model)))
                            .child(
                                text_button(
                                    "settings-translation-fetch-models",
                                    tr("settings.general.translation_fetch_models"),
                                )
                                .on_click(move |_, _, cx| {
                                    fetch.update(cx, |form, cx| form.fetch_models(cx))
                                }),
                            ),
                    )
                    .children(probe_line.map(|(text, color)| {
                        div()
                            .text_size(px(12.))
                            .line_height(px(16.))
                            .text_color(color)
                            .child(text)
                    })),
            ))
            .when(!models.is_empty(), |column| {
                let scrollable = models.len() > SCROLL_MENU_AFTER;
                column.child(control_row(
                    tr("settings.general.translation_fetched_models"),
                    "",
                    menu_select(
                        "settings-translation-fetched-models",
                        model_label,
                        SELECT_WIDTH,
                        false,
                        move |menu| {
                            let menu = if scrollable {
                                menu.max_h(px(MENU_MAX_HEIGHT)).scrollable(true)
                            } else {
                                menu
                            };
                            models.iter().fold(menu, |menu, name| {
                                let form = pick_form.clone();
                                let chosen = name.clone();
                                let selected = *name == current_model;
                                menu.item(
                                    PopupMenuItem::new(name.clone()).checked(selected).on_click(
                                        move |_, window, cx| {
                                            let chosen = chosen.clone();
                                            form.update(cx, |form, cx| {
                                                form.set_model(chosen, window, cx)
                                            });
                                        },
                                    ),
                                )
                            })
                        },
                    ),
                ))
            })
            .child(control_row(
                "",
                "",
                text_button(
                    "settings-translation-save",
                    tr("settings.general.translation_save"),
                )
                .on_click(move |_, window, cx| save.update(cx, |form, cx| form.submit(window, cx))),
            ))
    }
}

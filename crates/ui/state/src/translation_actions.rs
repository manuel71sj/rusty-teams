use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::stream::{self, StreamExt as _};
use gpui_kit::Context;
use serde_json::Value;
use teams_core::{
    Language, LanguageSettings, Translation, TranslationBehavior, TranslationStatus,
    TranslationTrigger, authoring_patch, behavior_patch, language_code, offered_language,
    parse_language_settings, target_patch,
};

use crate::app_state::{AppEvent, AppState};
use crate::notice::errors::localize_agent_message;
use crate::notice::short_error;
use crate::runtime;
use crate::translation::{TranslationProvider, TranslationProviderSettings, message_version};

const SETTINGS_META_KEY: &str = "translation_settings";
const PROVIDER_SETTINGS_META_KEY: &str = "translation.provider_settings";
const LANGUAGES_META_KEY: &str = "translation_languages";
const LANGUAGES_AT_META_KEY: &str = "translation_languages_at";
const LANGUAGES_TTL_HOURS: i64 = 24;
const DEFAULT_LOCALE: &str = "en";
const AUTO_DEBOUNCE: Duration = Duration::from_millis(300);
const STAMP_WINDOW: usize = 50;
const META_USER_ID: &str = "me_user_id";
const OPENAI_CONCURRENCY: usize = 4;

type TranslationOutcome = Result<Vec<Translation>, String>;

pub fn load_provider_settings(store: &store::Store) -> TranslationProviderSettings {
    store
        .meta(PROVIDER_SETTINGS_META_KEY)
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<TranslationProviderSettings>(&text).ok())
        .unwrap_or_default()
}

impl AppState {
    pub fn load_cached_translation_settings(&mut self) {
        self.translation.provider_settings = load_provider_settings(&self.store);
        self.translation.settings = self
            .store
            .meta(SETTINGS_META_KEY)
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| parse_language_settings(&value).ok());
        self.apply_regional_format();
        self.translation.languages = self
            .store
            .meta(LANGUAGES_META_KEY)
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str::<Vec<(String, String)>>(&text).ok())
            .map(|pairs| {
                pairs
                    .into_iter()
                    .map(|(code, name)| Language { code, name })
                    .collect()
            })
            .unwrap_or_default();
        self.translation.languages_fetched_at = self
            .store
            .meta(LANGUAGES_AT_META_KEY)
            .ok()
            .flatten()
            .and_then(|text| DateTime::parse_from_rfc3339(&text).ok())
            .map(|time| time.with_timezone(&Utc));
    }

    fn save_translation_settings(&self) {
        if let Some(settings) = &self.translation.settings {
            let _ = self
                .store
                .set_meta(SETTINGS_META_KEY, &settings.to_account_value().to_string());
        }
    }

    fn save_provider_settings(&self) -> Result<(), String> {
        let json = serde_json::to_string(&self.translation.provider_settings)
            .map_err(|error| error.to_string())?;
        self.store
            .set_meta(PROVIDER_SETTINGS_META_KEY, &json)
            .map_err(|error| error.to_string())
    }

    fn sync_provider_settings(&mut self) -> bool {
        let latest = load_provider_settings(&self.store);
        if self.translation.provider_settings != latest {
            self.translation.provider_settings = latest;
            self.translation.clear_cache_and_active();
            true
        } else {
            false
        }
    }

    pub fn set_translation_provider(
        &mut self,
        provider: TranslationProvider,
        cx: &mut Context<Self>,
    ) {
        if self.translation.provider_settings.provider == provider {
            return;
        }
        let previous = self.translation.provider_settings.clone();
        self.translation.provider_settings.provider = provider;
        if let Err(error) = self.save_provider_settings() {
            self.translation.provider_settings = previous;
            self.raise_notice(error, None, cx);
            return;
        }
        self.translation.clear_cache_and_active();
        self.translation_changed(cx);
        self.refresh_selected_translation(cx);
    }

    pub fn update_openai_translation_config(
        &mut self,
        base_url: String,
        model: String,
        api_key_id: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let next = TranslationProviderSettings {
            base_url: base_url.trim().trim_end_matches('/').to_owned(),
            model: model.trim().to_owned(),
            api_key_id,
            ..self.translation.provider_settings.clone()
        };
        if next == self.translation.provider_settings {
            return Ok(());
        }
        let previous = std::mem::replace(&mut self.translation.provider_settings, next);
        if let Err(error) = self.save_provider_settings() {
            self.translation.provider_settings = previous;
            return Err(error);
        }
        self.translation.clear_cache_and_active();
        self.translation_changed(cx);
        self.refresh_selected_translation(cx);
        Ok(())
    }

    pub fn set_openai_api_key_id(
        &mut self,
        api_key_id: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.translation.provider_settings.api_key_id == api_key_id {
            return Ok(());
        }
        let previous = self.translation.provider_settings.clone();
        self.translation.provider_settings.api_key_id = api_key_id;
        if let Err(error) = self.save_provider_settings() {
            self.translation.provider_settings = previous;
            return Err(error);
        }
        self.translation.clear_cache_and_active();
        self.translation_changed(cx);
        self.refresh_selected_translation(cx);
        Ok(())
    }

    pub fn save_openai_translation_config(
        &mut self,
        base_url: String,
        model: String,
        api_key_input: String,
        cx: &mut Context<Self>,
    ) -> tokio::sync::oneshot::Receiver<Result<bool, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let trimmed_url = base_url.trim().to_owned();
        let base_url = if trimmed_url.is_empty() {
            String::new()
        } else {
            match TranslationProviderSettings::validate_base_url(&trimmed_url) {
                Ok(url) => url,
                Err(error) => {
                    self.raise_notice(error.clone(), None, cx);
                    let _ = tx.send(Err(error));
                    return rx;
                }
            }
        };
        let model = model.trim().to_owned();
        let typed_key = api_key_input.trim().to_owned();
        if typed_key.is_empty() {
            let saved = load_provider_settings(&self.store);
            let saved_url = saved.base_url.trim().trim_end_matches('/');
            let url_changed = base_url != saved_url;
            let old_key_id = saved.api_key_id;
            let next_key_id = if url_changed {
                None
            } else {
                old_key_id.clone()
            };
            let has_key = next_key_id.is_some();
            match self.update_openai_translation_config(base_url, model, next_key_id, cx) {
                Ok(()) => {
                    self.raise_notice(
                        app_base::ui_locale::tr("settings.general.translation_saved"),
                        None,
                        cx,
                    );
                    if url_changed && let Some(old_id) = old_key_id {
                        let teams_account = self.account.clone();
                        let _ = runtime::spawn(async move {
                            let _ = crate::translation_openai_key::delete_api_key(
                                &teams_account,
                                &old_id,
                            )
                            .await;
                        });
                    }
                    let _ = tx.send(Ok(has_key));
                }
                Err(error) => {
                    self.raise_notice(error.clone(), None, cx);
                    let _ = tx.send(Err(error));
                }
            }
            return rx;
        }
        let teams_account = self.account.clone();
        let save_account = teams_account.clone();
        let receiver = runtime::spawn(async move {
            crate::translation_openai_key::save_api_key(&save_account, &typed_key).await
        });
        cx.spawn(async move |this, cx| {
            let save_result = receiver
                .await
                .unwrap_or_else(|_| Err(app_base::ui_locale::tr("state.cancelled")));
            let updated = this.update(cx, |state, cx| match save_result.clone() {
                Ok(new_key_id) => {
                    let old_key_id = load_provider_settings(&state.store).api_key_id;
                    match state.update_openai_translation_config(
                        base_url,
                        model,
                        Some(new_key_id.clone()),
                        cx,
                    ) {
                        Ok(()) => {
                            state.raise_notice(
                                app_base::ui_locale::tr("settings.general.translation_saved"),
                                None,
                                cx,
                            );
                            if let Some(old_id) = old_key_id {
                                let cleanup_account = teams_account.clone();
                                let _ = runtime::spawn(async move {
                                    let _ = crate::translation_openai_key::delete_api_key(
                                        &cleanup_account,
                                        &old_id,
                                    )
                                    .await;
                                });
                            }
                            let _ = tx.send(Ok(true));
                        }
                        Err(error) => {
                            let rollback_account = teams_account.clone();
                            let _ = runtime::spawn(async move {
                                let _ = crate::translation_openai_key::delete_api_key(
                                    &rollback_account,
                                    &new_key_id,
                                )
                                .await;
                            });
                            state.raise_notice(error.clone(), None, cx);
                            let _ = tx.send(Err(error));
                        }
                    }
                }
                Err(error) => {
                    state.raise_notice(error.clone(), None, cx);
                    let _ = tx.send(Err(error));
                }
            });
            if updated.is_err()
                && let Ok(new_key_id) = save_result
            {
                let _ = runtime::spawn(async move {
                    let _ =
                        crate::translation_openai_key::delete_api_key(&teams_account, &new_key_id)
                            .await;
                });
            }
        })
        .detach();
        rx
    }

    pub fn clear_openai_translation_key(
        &mut self,
        cx: &mut Context<Self>,
    ) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let old_key_id = load_provider_settings(&self.store).api_key_id;
        if let Err(error) = self.set_openai_api_key_id(None, cx) {
            self.raise_notice(error.clone(), None, cx);
            let _ = tx.send(Err(error));
            return rx;
        }
        let Some(old_id) = old_key_id else {
            self.raise_notice(
                app_base::ui_locale::tr("settings.general.translation_key_cleared"),
                None,
                cx,
            );
            let _ = tx.send(Ok(()));
            return rx;
        };
        let teams_account = self.account.clone();
        let receiver = runtime::spawn(async move {
            crate::translation_openai_key::delete_api_key(&teams_account, &old_id).await
        });
        cx.spawn(async move |this, cx| {
            let result = receiver
                .await
                .unwrap_or_else(|_| Err(app_base::ui_locale::tr("state.cancelled")));
            let _ = this.update(cx, |state, cx| {
                let notice = match &result {
                    Ok(()) => app_base::ui_locale::tr("settings.general.translation_key_cleared"),
                    Err(error) => error.clone(),
                };
                state.raise_notice(notice, None, cx);
            });
            let _ = tx.send(result);
        })
        .detach();
        rx
    }

    pub fn set_fallback_translation_target(&mut self, code: &str, cx: &mut Context<Self>) {
        let normalized = language_code(code);
        if self
            .translation
            .provider_settings
            .fallback_target
            .as_deref()
            == Some(normalized.as_str())
        {
            return;
        }
        let previous = self.translation.provider_settings.clone();
        self.translation.provider_settings.fallback_target = Some(normalized);
        if let Err(error) = self.save_provider_settings() {
            self.translation.provider_settings = previous;
            self.raise_notice(error, None, cx);
            return;
        }
        self.translation.clear_cache_and_active();
        self.translation_changed(cx);
        self.refresh_selected_translation(cx);
    }

    fn save_translation_languages(&self) {
        let pairs: Vec<(&str, &str)> = self
            .translation
            .languages
            .iter()
            .map(|language| (language.code.as_str(), language.name.as_str()))
            .collect();
        let _ = self.store.set_meta(
            LANGUAGES_META_KEY,
            &serde_json::to_string(&pairs).unwrap_or_default(),
        );
        if let Some(fetched_at) = self.translation.languages_fetched_at {
            let _ = self
                .store
                .set_meta(LANGUAGES_AT_META_KEY, &fetched_at.to_rfc3339());
        }
    }

    pub fn refresh_translation_settings(&mut self, cx: &mut Context<Self>) {
        let previous_target = self.translation.target();
        let previous_provider = self.translation.provider_settings.clone();
        self.load_cached_translation_settings();
        if self.translation.provider_settings != previous_provider {
            self.translation.clear_cache_and_active();
        } else if self.translation.target() != previous_target {
            self.translation.invalidate_active();
        }
        let Some(engine) = self.engine.clone() else {
            return;
        };
        let languages_stale = self.translation.languages.is_empty()
            || self.translation.languages_fetched_at.is_none_or(|fetched| {
                Utc::now() - fetched > chrono::Duration::hours(LANGUAGES_TTL_HOURS)
            });
        let cached_locale = self
            .translation
            .settings
            .as_ref()
            .and_then(|settings| settings.display_locale.clone());
        let receiver = runtime::spawn(async move {
            let settings = engine.language_settings().await;
            let locale = settings
                .as_ref()
                .ok()
                .and_then(|settings| settings.display_locale.clone())
                .or(cached_locale)
                .unwrap_or_else(|| DEFAULT_LOCALE.to_owned());
            let languages = if languages_stale {
                engine.translation_languages(&locale).await.ok()
            } else {
                None
            };
            (settings, languages)
        });
        cx.spawn(async move |this, cx| {
            let Ok((settings, languages)) = receiver.await else {
                return;
            };
            this.update(cx, |state, cx| {
                let previous_target = state.translation.target();
                match settings {
                    Ok(settings) => {
                        state.translation.settings = Some(settings);
                        state.apply_regional_format();
                        state.save_translation_settings();
                    }
                    Err(error) => {
                        state.account_settings_failed = true;
                        state
                            .diagnostics
                            .record(format!("translation settings: read failed: {error}"));
                    }
                }
                if languages_stale && languages.is_none() {
                    state.account_settings_failed = true;
                }
                if state.translation.target() != previous_target {
                    state.translation.invalidate_active();
                }
                if let Some(languages) = languages.filter(|languages| !languages.is_empty()) {
                    state.translation.languages = languages;
                    state.translation.languages_fetched_at = Some(Utc::now());
                    state.save_translation_languages();
                }
                state.translation_changed(cx);
                state.refresh_selected_translation(cx);
            })
            .ok();
        })
        .detach();
    }

    fn translation_changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(AppEvent::Translation);
        cx.notify();
    }

    fn refresh_selected_translation(&mut self, cx: &mut Context<Self>) {
        let Some(selection) = self.selection.clone() else {
            return;
        };
        self.refresh_language_stamps(selection.conversation_id(), cx);
        self.schedule_auto_translate(selection.conversation_id(), cx);
    }

    pub fn refresh_language_stamps(&mut self, conversation_id: &str, cx: &mut Context<Self>) {
        if self.translation.settings.is_none()
            || self.translation.behavior() == TranslationBehavior::Never
        {
            return;
        }
        if self.mode.demo {
            let stamps = crate::demo::language_stamps(conversation_id);
            if self.translation.merge_stamps(conversation_id, stamps) {
                self.translation_changed(cx);
            }
            self.schedule_auto_translate(conversation_id, cx);
            return;
        }
        let Some(engine) = self.engine.clone() else {
            return;
        };
        let unasked = self.unasked_message_ids(conversation_id);
        if unasked.is_empty()
            || !self
                .translation
                .stamps_in_flight
                .insert(conversation_id.to_owned())
        {
            return;
        }
        let conversation_id = conversation_id.to_owned();
        let requested = conversation_id.clone();
        let receiver = runtime::spawn(async move { engine.language_stamps(&requested).await });
        cx.spawn(async move |this, cx| {
            let outcome = receiver.await;
            this.update(cx, |state, cx| {
                state.translation.stamps_in_flight.remove(&conversation_id);
                let Ok(Ok(found)) = outcome else {
                    return;
                };
                state.translation.mark_asked(&conversation_id, unasked);
                let stamps: HashMap<String, String> = found
                    .into_iter()
                    .map(|entry| (entry.message_id, entry.stamp))
                    .collect();
                if state.translation.merge_stamps(&conversation_id, stamps) {
                    state.translation_changed(cx);
                }
                state.schedule_auto_translate(&conversation_id, cx);
            })
            .ok();
        })
        .detach();
    }

    fn unasked_message_ids(&self, conversation_id: &str) -> Vec<String> {
        let my_user_id = self.store.meta(META_USER_ID).ok().flatten();
        let records = self
            .store
            .messages(conversation_id, None, STAMP_WINDOW)
            .unwrap_or_default();
        records
            .into_iter()
            .filter(|record| !record.deleted && record.sender_id != my_user_id)
            .map(|record| record.message_id)
            .filter(|message_id| !self.translation.was_asked(conversation_id, message_id))
            .collect()
    }

    fn schedule_auto_translate(&mut self, conversation_id: &str, cx: &mut Context<Self>) {
        if self.translation.behavior() != TranslationBehavior::Auto
            || !self
                .translation
                .auto_scheduled
                .insert(conversation_id.to_owned())
        {
            return;
        }
        let conversation_id = conversation_id.to_owned();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AUTO_DEBOUNCE).await;
            this.update(cx, |state, cx| {
                state.translation.auto_scheduled.remove(&conversation_id);
                state.run_auto_translate(&conversation_id, cx);
            })
            .ok();
        })
        .detach();
    }

    fn run_auto_translate(&mut self, conversation_id: &str, cx: &mut Context<Self>) {
        if self.translation.behavior() != TranslationBehavior::Auto {
            return;
        }
        let Some(stamps) = self.translation.stamps.get(conversation_id).cloned() else {
            return;
        };
        let ids: Vec<String> = stamps.keys().cloned().collect();
        let records = self
            .store
            .messages_by_id(conversation_id, &ids)
            .unwrap_or_default();
        let my_user_id = self.store.meta(META_USER_ID).ok().flatten();
        let (target, never) = (self.translation.target(), self.translation.never_codes());
        let mut due: Vec<(String, i64)> = records
            .values()
            .filter(|record| !record.deleted && record.sender_id != my_user_id)
            .filter(|record| {
                let id = &record.message_id;
                !self.translation.is_pending(conversation_id, id)
                    && !self.translation.is_failed(conversation_id, id)
                    && !self
                        .translation
                        .is_cached(conversation_id, id, message_version(record))
            })
            .filter(|record| {
                stamps
                    .get(&record.message_id)
                    .and_then(|stamp| offered_language(stamp, &target, &never))
                    .is_some()
            })
            .map(|record| (record.message_id.clone(), message_version(record)))
            .collect();
        if due.is_empty() {
            return;
        }
        due.sort();
        let trigger = TranslationTrigger::Automatic {
            known_languages: never,
        };
        self.request_translation(conversation_id, due, trigger, cx);
    }

    /// Offer link, menu item, retry and the See original toggle: flips a stored translation or asks for a new one.
    pub fn translate_message(
        &mut self,
        conversation_id: &str,
        message_id: &str,
        cx: &mut Context<Self>,
    ) {
        if self.sync_provider_settings() {
            self.translation_changed(cx);
        }
        if self.translation.is_pending(conversation_id, message_id) {
            return;
        }
        let Some(record) = self.message_record(conversation_id, message_id) else {
            return;
        };
        let version = message_version(&record);
        if self
            .translation
            .is_cached(conversation_id, message_id, version)
        {
            self.translation.toggle(conversation_id, message_id);
            self.translation_changed(cx);
            return;
        }
        let items = vec![(message_id.to_owned(), version)];
        self.request_translation(conversation_id, items, TranslationTrigger::OnDemand, cx);
    }

    fn request_translation(
        &mut self,
        conversation_id: &str,
        items: Vec<(String, i64)>,
        trigger: TranslationTrigger,
        cx: &mut Context<Self>,
    ) {
        if self.sync_provider_settings() {
            self.translation_changed(cx);
        }
        let request_gen = self.translation.generation();
        let target = self.translation.target();
        app_base::diagnostics::record(format!(
            "translation: start (provider={:?}, target={target}, count={})",
            self.translation.provider(),
            items.len()
        ));
        if self.translation.provider() == TranslationProvider::OpenAi {
            self.request_openai_translation(
                conversation_id,
                items,
                trigger,
                request_gen,
                target,
                cx,
            );
            return;
        }
        let engine = self.engine.clone();
        if engine.is_none() && !self.mode.demo {
            return;
        }
        for (message_id, _) in &items {
            self.translation.start(conversation_id, message_id);
        }
        self.translation_changed(cx);
        let conversation_id = conversation_id.to_owned();
        let Some(engine) = engine else {
            let outcome = Ok(crate::demo::translations(
                &items.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
            ));
            self.apply_translations(&conversation_id, &items, request_gen, &target, outcome, cx);
            return;
        };
        let ids: Vec<String> = items.iter().map(|(id, _)| id.clone()).collect();
        let (requested_conversation, requested_target) = (conversation_id.clone(), target.clone());
        let receiver = runtime::spawn(async move {
            engine
                .translate_messages(&requested_conversation, &ids, &requested_target, &trigger)
                .await
        });
        let log = self.diagnostics.clone();
        cx.spawn(async move |this, cx| {
            let outcome = match receiver.await {
                Ok(Ok(translations)) => {
                    for translation in &translations {
                        if !matches!(
                            translation.status,
                            TranslationStatus::Done | TranslationStatus::NotNeeded
                        ) {
                            log.record(format!(
                                "translation: message not translated: {:?}",
                                translation.status
                            ));
                        }
                    }
                    Ok(translations)
                }
                Ok(Err(error)) => {
                    log.record(format!(
                        "translation(teams): request failed (target={target}): {error}"
                    ));
                    Err(short_error(&error))
                }
                Err(_) => Err(app_base::ui_locale::tr("state.cancelled")),
            };
            this.update(cx, |state, cx| {
                state.sync_provider_settings();
                state.apply_translations(
                    &conversation_id,
                    &items,
                    request_gen,
                    &target,
                    outcome,
                    cx,
                );
            })
            .ok();
        })
        .detach();
    }

    fn request_openai_translation(
        &mut self,
        conversation_id: &str,
        items: Vec<(String, i64)>,
        trigger: TranslationTrigger,
        request_gen: u64,
        target: String,
        cx: &mut Context<Self>,
    ) {
        let is_on_demand = matches!(trigger, TranslationTrigger::OnDemand);
        let base_url = TranslationProviderSettings::validate_base_url(
            &self.translation.provider_settings.base_url,
        );
        let model = self.translation.provider_settings.model.trim().to_owned();
        let Ok(base_url) = base_url else {
            if is_on_demand {
                self.raise_notice(
                    app_base::ui_locale::tr("settings.general.translation_openai_incomplete"),
                    None,
                    cx,
                );
            }
            return;
        };
        if model.is_empty() {
            if is_on_demand {
                self.raise_notice(
                    app_base::ui_locale::tr("settings.general.translation_openai_incomplete"),
                    None,
                    cx,
                );
            }
            return;
        }
        let ids: Vec<String> = items.iter().map(|(id, _)| id.clone()).collect();
        let records = self
            .store
            .messages_by_id(conversation_id, &ids)
            .unwrap_or_default();
        let mut work_items = Vec::new();
        let mut work_pairs = Vec::new();
        for (message_id, version) in items {
            let html = records
                .get(&message_id)
                .map(|record| record.body_html.trim())
                .filter(|html| !html.is_empty());
            match html {
                Some(html) => {
                    self.translation.start(conversation_id, &message_id);
                    work_items.push((message_id.clone(), html.to_owned()));
                    work_pairs.push((message_id, version));
                }
                None => {
                    app_base::diagnostics::record(format!(
                        "translation(openai): empty body_html for message (target={target})"
                    ));
                    self.translation.fail(conversation_id, &message_id);
                }
            }
        }
        self.translation_changed(cx);
        if work_items.is_empty() {
            return;
        }
        let target_name = self.translation.language_name(&target);
        let system = translation_system_prompt(&target, &target_name);
        let expected_settings = self.translation.provider_settings.clone();
        let api_key_id = expected_settings.api_key_id.clone();
        let (expected_gen, live_gen) = self.translation.generation_token();
        let store = self.store.clone();
        let teams_account = self.account.clone();
        let conversation_id = conversation_id.to_owned();
        let log_target = target.clone();
        let receiver = runtime::spawn(async move {
            if live_gen.load(Ordering::Acquire) != expected_gen
                || load_provider_settings(&store) != expected_settings
            {
                return (Ok(Vec::new()), None);
            }
            let api_key = if let Some(key_id) = api_key_id.as_deref() {
                match crate::translation_openai_key::load_required_api_key(&teams_account, key_id)
                    .await
                {
                    Ok(key) => key,
                    Err(error) => {
                        app_base::diagnostics::record(format!(
                            "translation(openai): key load failed (target={log_target}): {error}"
                        ));
                        return (Err(error.clone()), Some(error));
                    }
                }
            } else {
                String::new()
            };
            let profile = agents::AgentProfile {
                backend: agents::AgentBackend::OpenAi {
                    base_url,
                    model,
                    api_key,
                },
                ..agents::AgentProfile::default()
            };
            let results: Vec<Option<(String, Result<String, String>)>> = stream::iter(work_items)
                .map(|(message_id, body_html)| {
                    let profile = &profile;
                    let system = &system;
                    let live_gen = &live_gen;
                    let store = &store;
                    let expected_settings = &expected_settings;
                    async move {
                        if live_gen.load(Ordering::Acquire) != expected_gen
                            || load_provider_settings(store) != *expected_settings
                        {
                            return None;
                        }
                        let translated = agents::complete_text(profile, system, &body_html)
                            .await
                            .and_then(|raw| {
                                clean_translated_html(&raw).ok_or_else(|| {
                                    app_base::ui_locale::tr("errors.agent.empty_answer")
                                })
                            });
                        Some((message_id, translated))
                    }
                })
                .buffer_unordered(OPENAI_CONCURRENCY)
                .collect()
                .await;
            let mut translations = Vec::new();
            let mut first_error = None;
            for (message_id, result) in results.into_iter().flatten() {
                match result {
                    Ok(html) => translations.push(Translation {
                        message_id,
                        version: None,
                        status: TranslationStatus::Done,
                        content_html: Some(html),
                        subject: None,
                        title: None,
                    }),
                    Err(error) => {
                        app_base::diagnostics::record(format!(
                            "translation(openai): request failed (target={log_target}): {error}"
                        ));
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
            }
            (Ok(translations), first_error)
        });
        cx.spawn(async move |this, cx| {
            let (outcome, first_error) = match receiver.await {
                Ok(result) => result,
                Err(_) => {
                    let cancelled = app_base::ui_locale::tr("state.cancelled");
                    (Err(cancelled.clone()), Some(cancelled))
                }
            };
            this.update(cx, |state, cx| {
                state.sync_provider_settings();
                let applied = state.apply_translations(
                    &conversation_id,
                    &work_pairs,
                    request_gen,
                    &target,
                    outcome,
                    cx,
                );
                if applied
                    && is_on_demand
                    && let Some(error) = first_error
                {
                    state.raise_notice(localize_agent_message(&error), None, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn apply_translations(
        &mut self,
        conversation_id: &str,
        items: &[(String, i64)],
        request_gen: u64,
        target: &str,
        outcome: TranslationOutcome,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.translation.generation() != request_gen {
            return false;
        }
        let answered = outcome.unwrap_or_default();
        for (message_id, version) in items {
            let entry = answered
                .iter()
                .find(|translation| translation.message_id == *message_id);
            let html = entry
                .filter(|translation| translation.status == TranslationStatus::Done)
                .and_then(|translation| translation.content_html.clone());
            match html {
                Some(html) => {
                    self.translation
                        .finish(conversation_id, message_id, *version, target, html)
                }
                None => {
                    match entry {
                        Some(entry) => app_base::diagnostics::record(format!(
                            "translation: skipped or failed (target={target}, status={:?}, has_html={})",
                            entry.status,
                            entry.content_html.is_some()
                        )),
                        None => app_base::diagnostics::record(format!(
                            "translation: no matching result (target={target}, answered_count={})",
                            answered.len()
                        )),
                    }
                    self.translation.fail(conversation_id, message_id);
                }
            }
        }
        self.translation_changed(cx);
        true
    }

    pub fn set_translation_target(&mut self, code: &str, cx: &mut Context<Self>) {
        let Some(settings) = self.translation.settings.clone() else {
            return;
        };
        let mut updated = settings.clone();
        updated.target_locale = Some(code.to_owned());
        self.update_language_settings(
            app_base::ui_locale::tr("state.label.translation_language"),
            updated,
            target_patch(code),
            cx,
        );
    }

    pub fn set_translation_behavior(
        &mut self,
        behavior: TranslationBehavior,
        cx: &mut Context<Self>,
    ) {
        let Some(settings) = self.translation.settings.clone() else {
            return;
        };
        let patch = behavior_patch(&settings, behavior);
        let mut updated = settings;
        updated.behavior = behavior;
        updated.preferences = patch["translationPreferences"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        self.update_language_settings(
            app_base::ui_locale::tr("state.label.translation_setting"),
            updated,
            patch,
            cx,
        );
    }

    pub fn never_translate_language(&mut self, code: &str, cx: &mut Context<Self>) {
        let Some(settings) = self.translation.settings.clone() else {
            return;
        };
        let locales = settings.with_never_translate(code);
        self.set_never_translate_locales(settings, locales, cx);
    }

    pub fn allow_translating_language(&mut self, code: &str, cx: &mut Context<Self>) {
        let Some(settings) = self.translation.settings.clone() else {
            return;
        };
        let locales = settings.without_never_translate(code);
        self.set_never_translate_locales(settings, locales, cx);
    }

    fn set_never_translate_locales(
        &mut self,
        settings: LanguageSettings,
        locales: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let patch = authoring_patch(&locales);
        let mut updated = settings;
        updated.authoring_locales = locales;
        self.update_language_settings(
            app_base::ui_locale::tr("state.label.translation_setting"),
            updated,
            patch,
            cx,
        );
    }

    fn update_language_settings(
        &mut self,
        label: String,
        updated: LanguageSettings,
        patch: Value,
        cx: &mut Context<Self>,
    ) {
        let Some(engine_or_demo) = self.chat_action_engine(cx) else {
            return;
        };
        let previous_target = self.translation.target();
        let previous = self.translation.settings.replace(updated);
        if self.translation.target() != previous_target {
            self.translation.clear_cache_and_active();
        } else {
            self.translation.invalidate_active();
        }
        self.save_translation_settings();
        self.translation_changed(cx);
        self.refresh_selected_translation(cx);
        let Some(engine) = engine_or_demo else {
            return;
        };
        self.run_chat_action(
            label,
            async move { engine.patch_language_settings(patch).await },
            move |state, cx| {
                let before_rollback = state.translation.target();
                state.translation.settings = previous;
                if state.translation.target() != before_rollback {
                    state.translation.clear_cache_and_active();
                } else {
                    state.translation.invalidate_active();
                }
                state.save_translation_settings();
                state.translation_changed(cx);
            },
            |_, _| {},
            cx,
        );
    }
}

fn translation_system_prompt(target_code: &str, target_name: &str) -> String {
    format!(
        "Translate the user's Microsoft Teams HTML message fragment into {target_name} ({target_code}).\n\
        Rules:\n\
        1. Translate only human-readable text into {target_name}.\n\
        2. Preserve every HTML tag and attribute (<p>, <br>, <strong>, <b>, <em>, <i>, <a href=\"...\">, <at id=\"...\">, <ul>, <ol>, <li>, <blockquote>, <emoji>, <customemoji>, <attachment>) without changing URLs or mention ids.\n\
        3. Do not translate text inside <code> or <pre> blocks.\n\
        4. If the message is already in {target_name}, return the original HTML unchanged.\n\
        5. Output only the translated HTML fragment without markdown code fences or explanations."
    )
}

pub fn clean_translated_html(raw: &str) -> Option<String> {
    let mut text = raw.trim();
    if let Some(after_open) = text.strip_prefix("```") {
        if let Some((lang_line, body)) = after_open.split_once('\n') {
            let lang = lang_line.trim();
            let valid_tag = lang
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            if valid_tag && let Some(inner) = body.trim_end().strip_suffix("```") {
                text = inner.trim();
            }
        } else if let Some(inner) = after_open.strip_suffix("```") {
            let inner = inner.trim();
            let stripped = inner
                .strip_prefix("html")
                .or_else(|| inner.strip_prefix("xml"))
                .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
                .unwrap_or(inner);
            text = stripped.trim();
        }
    }
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use gpui_kit::{AppContext as _, TestAppContext};
    use store::{MessageRecord, Store};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::app_state::Mode;
    use crate::translation::TranslationLine;

    #[test]
    fn clean_translated_html_strips_markdown_fences_and_preserves_inner_code() {
        assert_eq!(
            clean_translated_html("```html\n<p>Hello <at id=\"0\">Kim</at></p>\n```"),
            Some("<p>Hello <at id=\"0\">Kim</at></p>".to_owned())
        );
        assert_eq!(
            clean_translated_html("```\n<p>Use</p>\n<pre><code>let x = 1;</code></pre>\n```"),
            Some("<p>Use</p>\n<pre><code>let x = 1;</code></pre>".to_owned())
        );
        assert_eq!(
            clean_translated_html("```html <p>Inline</p>```"),
            Some("<p>Inline</p>".to_owned())
        );
        assert_eq!(
            clean_translated_html("<p>Keep <code>`x`</code> intact</p>"),
            Some("<p>Keep <code>`x`</code> intact</p>".to_owned())
        );
        assert_eq!(clean_translated_html("```html\n   \n```"), None);
        assert_eq!(clean_translated_html("   "), None);
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> (String, String) {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                break buffer.len();
            }
            buffer.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buffer.len() < header_end + content_length {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..n]);
        }
        let body = String::from_utf8_lossy(&buffer[header_end..]).to_string();
        (headers, body)
    }

    fn spawn_mock_openai(
        delay: Duration,
        fail_match: Option<&'static str>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let seen_headers = Arc::new(Mutex::new(Vec::new()));
        let captured = seen_headers.clone();
        let listener = runtime::handle()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        runtime::handle().spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let captured = captured.clone();
                tokio::spawn(async move {
                    let (headers, body) = read_http_request(&mut stream).await;
                    captured.lock().unwrap().push(headers);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let (status, json) = if fail_match.is_some_and(|needle| body.contains(needle)) {
                        (
                            "500 Internal Server Error",
                            r#"{"error":{"message":"mock failure"}}"#.to_owned(),
                        )
                    } else {
                        (
                            "200 OK",
                            r#"{"choices":[{"message":{"content":"```html\n<p>안녕하세요 <at id=\"0\">Kim</at></p>\n```"}}]}"#.to_owned(),
                        )
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                        json.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}/v1"), seen_headers)
    }

    fn store_message(store: &Store, id: &str, html: &str) {
        store
            .upsert_messages(&[MessageRecord {
                conversation_id: "chat-1".to_owned(),
                message_id: id.to_owned(),
                body_html: html.to_owned(),
                ..MessageRecord::default()
            }])
            .unwrap();
    }

    #[gpui_kit::test]
    fn openai_translation_end_to_end_via_mock_http(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let (base_url, headers) = spawn_mock_openai(Duration::ZERO, Some("fail-me"));
        let store = Arc::new(Store::open_in_memory().unwrap());
        store_message(&store, "m1", "<p>Hello <at id=\"0\">Kim</at></p>");
        store_message(&store, "m2", "<p>fail-me</p>");
        store_message(&store, "m3", "<p>Second message</p>");

        let app = cx.update(|cx| cx.new(|_| AppState::new(store.clone(), Mode::default())));
        cx.update(|cx| {
            app.update(cx, |state, cx| {
                state.set_translation_provider(TranslationProvider::OpenAi, cx);
                state
                    .update_openai_translation_config(base_url.clone(), "llama3.2".into(), None, cx)
                    .unwrap();
                state.set_fallback_translation_target("ko", cx);
                state.translate_message("chat-1", "m1", cx);
                assert!(state.translation.is_pending("chat-1", "m1"));
            });
        });

        for _ in 0..80 {
            cx.run_until_parked();
            let done = cx.update(|cx| app.read(cx).translation.is_cached("chat-1", "m1", 0));
            if done {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        cx.update(|cx| {
            let state = app.read(cx);
            assert!(state.translation.is_cached("chat-1", "m1", 0));
            let context = state.translation.context_for("chat-1");
            assert!(context.enabled);
            assert!(context.suppress_offers);
            let row = context.resolve(
                &MessageRecord {
                    conversation_id: "chat-1".to_owned(),
                    message_id: "m1".to_owned(),
                    ..MessageRecord::default()
                },
                false,
            );
            assert_eq!(
                row.translated_html.as_deref(),
                Some("<p>안녕하세요 <at id=\"0\">Kim</at></p>")
            );
            assert_eq!(
                row.line,
                Some(TranslationLine::Translated {
                    language: None,
                    showing_original: false,
                })
            );
            let recorded = headers.lock().unwrap();
            assert!(!recorded.is_empty());
            assert!(
                recorded
                    .iter()
                    .all(|h| !h.to_ascii_lowercase().contains("authorization:"))
            );
        });

        // Batch with partial failure isolates failed item without breaking succeeded items.
        cx.update(|cx| {
            app.update(cx, |state, cx| {
                let target = state.translation.target();
                let request_gen = state.translation.generation();
                state.request_openai_translation(
                    "chat-1",
                    vec![("m2".into(), 0), ("m3".into(), 0)],
                    TranslationTrigger::Automatic {
                        known_languages: vec![],
                    },
                    request_gen,
                    target,
                    cx,
                );
            });
        });

        for _ in 0..80 {
            cx.run_until_parked();
            let settled = cx.update(|cx| {
                let state = app.read(cx);
                state.translation.is_failed("chat-1", "m2")
                    && state.translation.is_cached("chat-1", "m3", 0)
            });
            if settled {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        cx.update(|cx| {
            let state = app.read(cx);
            assert!(state.translation.is_failed("chat-1", "m2"));
            assert!(state.translation.is_cached("chat-1", "m3", 0));
            assert!(state.notice.is_none());
        });

        // Stale response after switching provider/target is discarded.
        let (slow_url, _) = spawn_mock_openai(Duration::from_millis(120), None);
        cx.update(|cx| {
            app.update(cx, |state, cx| {
                state
                    .update_openai_translation_config(slow_url, "llama3.2".into(), None, cx)
                    .unwrap();
                state.translate_message("chat-1", "m1", cx);
                assert!(state.translation.is_pending("chat-1", "m1"));
                state.set_translation_provider(TranslationProvider::Teams, cx);
                assert!(!state.translation.is_pending("chat-1", "m1"));
            });
        });
        std::thread::sleep(Duration::from_millis(180));
        cx.run_until_parked();
        cx.update(|cx| {
            let state = app.read(cx);
            assert!(!state.translation.is_cached("chat-1", "m1", 0));
            assert!(!state.translation.is_pending("chat-1", "m1"));
        });
    }

    #[gpui_kit::test]
    fn openai_batch_aborts_subsequent_requests_when_invalidated(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let (slow_url, headers) = spawn_mock_openai(Duration::from_millis(120), None);
        let store = Arc::new(Store::open_in_memory().unwrap());
        let mut items = Vec::new();
        for index in 1..=8 {
            let id = format!("b{index}");
            store_message(&store, &id, "<p>Batch message</p>");
            items.push((id, 0));
        }

        let app = cx.update(|cx| cx.new(|_| AppState::new(store.clone(), Mode::default())));
        cx.update(|cx| {
            app.update(cx, |state, cx| {
                state.set_translation_provider(TranslationProvider::OpenAi, cx);
                state
                    .update_openai_translation_config(slow_url, "llama3.2".into(), None, cx)
                    .unwrap();
                let target = state.translation.target();
                let request_gen = state.translation.generation();
                state.request_openai_translation(
                    "chat-1",
                    items.clone(),
                    TranslationTrigger::Automatic {
                        known_languages: vec![],
                    },
                    request_gen,
                    target,
                    cx,
                );
            });
        });

        for _ in 0..50 {
            if !headers.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !headers.lock().unwrap().is_empty(),
            "batch never started sending requests"
        );

        cx.update(|cx| {
            app.update(cx, |state, _| {
                state.translation.clear_cache_and_active();
            });
        });

        std::thread::sleep(Duration::from_millis(220));
        cx.run_until_parked();

        let sent = headers.lock().unwrap().len();
        assert!(
            (1..=OPENAI_CONCURRENCY).contains(&sent),
            "expected subsequent queued requests to be aborted, sent {sent}"
        );
        cx.update(|cx| {
            let state = app.read(cx);
            for (id, _) in &items {
                assert!(!state.translation.is_cached("chat-1", id, 0));
                assert!(!state.translation.is_pending("chat-1", id));
            }
        });
    }

    #[gpui_kit::test]
    fn shared_store_update_from_another_org_aborts_in_flight_batch_and_policy_invalidates(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let (slow_url, headers) = spawn_mock_openai(Duration::from_millis(120), None);
        let home = Arc::new(Store::open_in_memory().unwrap());
        let guest = Arc::new(Store::open_in_memory().unwrap());
        guest.take_app_settings_from(home.clone());
        let mut items = Vec::new();
        for index in 1..=8 {
            let id = format!("s{index}");
            store_message(&guest, &id, "<p>Shared message</p>");
            items.push((id, 0));
        }

        let home_app = cx.update(|cx| cx.new(|_| AppState::new(home.clone(), Mode::default())));
        let guest_app = cx.update(|cx| cx.new(|_| AppState::new(guest.clone(), Mode::default())));

        cx.update(|cx| {
            home_app.update(cx, |state, cx| {
                state.set_translation_provider(TranslationProvider::OpenAi, cx);
                state
                    .update_openai_translation_config(slow_url, "llama3.2".into(), None, cx)
                    .unwrap();
            });
            guest_app.update(cx, |state, cx| {
                let target = state.translation.target();
                let request_gen = state.translation.generation();
                state.request_translation(
                    "chat-1",
                    items.clone(),
                    TranslationTrigger::Automatic {
                        known_languages: vec![],
                    },
                    cx,
                );
                let _ = (target, request_gen);
            });
        });

        for _ in 0..50 {
            if !headers.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!headers.lock().unwrap().is_empty());

        // Another org changes shared provider settings while guest's batch is in flight.
        cx.update(|cx| {
            home_app.update(cx, |state, cx| {
                state.set_translation_provider(TranslationProvider::Teams, cx);
            });
        });

        std::thread::sleep(Duration::from_millis(220));
        cx.run_until_parked();

        let sent = headers.lock().unwrap().len();
        assert!(
            (1..=OPENAI_CONCURRENCY).contains(&sent),
            "expected cross-org change to abort queued requests, sent {sent}"
        );
        cx.update(|cx| {
            let state = guest_app.read(cx);
            assert_eq!(state.translation.provider(), TranslationProvider::Teams);
            for (id, _) in &items {
                assert!(!state.translation.is_cached("chat-1", id, 0));
                assert!(!state.translation.is_pending("chat-1", id));
            }
        });

        // Behavior and never-translate changes invalidate active translations, and pending messages skip duplicate translate_message.
        cx.update(|cx| {
            let mut mode = Mode::default();
            mode.demo = true;
            let demo_app = cx.new(|_| AppState::new(home.clone(), mode));
            demo_app.update(cx, |state, cx| {
                state.translation.settings = Some(LanguageSettings::default());
                state.translation.start("chat-1", "s1");
                let gen_before = state.translation.generation();
                // Duplicate translate_message while pending must be ignored.
                state.translate_message("chat-1", "s1", cx);
                assert_eq!(state.translation.generation(), gen_before);
                state.set_translation_behavior(TranslationBehavior::Never, cx);
                let gen_after_behavior = state.translation.generation();
                assert!(gen_after_behavior > gen_before);
                assert!(!state.translation.is_pending("chat-1", "s1"));
                state.never_translate_language("fr", cx);
                assert!(state.translation.generation() > gen_after_behavior);
            });
        });
    }

    #[gpui_kit::test]
    fn missing_keyring_entry_fails_without_empty_key_fallback(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let (base_url, headers) = spawn_mock_openai(Duration::ZERO, None);
        let store = Arc::new(Store::open_in_memory().unwrap());
        store_message(&store, "m1", "<p>Hello</p>");

        let app = cx.update(|cx| cx.new(|_| AppState::new(store.clone(), Mode::default())));
        cx.update(|cx| {
            app.update(cx, |state, cx| {
                state.set_translation_provider(TranslationProvider::OpenAi, cx);
                state
                    .update_openai_translation_config(
                        base_url,
                        "llama3.2".into(),
                        Some("nonexistent-key-id".into()),
                        cx,
                    )
                    .unwrap();
                state.translate_message("chat-1", "m1", cx);
            });
        });

        for _ in 0..80 {
            cx.run_until_parked();
            let settled = cx.update(|cx| app.read(cx).translation.is_failed("chat-1", "m1"));
            if settled {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        cx.update(|cx| {
            let state = app.read(cx);
            assert!(state.translation.is_failed("chat-1", "m1"));
            assert!(state.notice.is_some());
            assert!(headers.lock().unwrap().is_empty());
        });
    }
}

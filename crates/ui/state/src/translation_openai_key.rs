//! API key storage for the OpenAI-compatible translation provider.
//!
//! Only the secret itself lives in the OS keyring under a random key id;
//! non-sensitive provider configuration (including `api_key_id`) lives in
//! `store::app_settings`.

use store::account::Account;

const SERVICE: &str = "rusty-teams.translation-openai";

fn entry_name(teams_account: &Account, key_id: &str) -> String {
    teams_account
        .scoped(&format!("api-key:{key_id}"))
        .into_owned()
}

pub async fn load_api_key(teams_account: &Account, key_id: &str) -> Result<Option<String>, String> {
    let name = entry_name(teams_account, key_id);
    spawn_blocking(move || {
        let entry = store::keyring_entry(SERVICE, &name).map_err(|error| error.to_string())?;
        match entry.get_password() {
            Ok(secret) if secret.trim().is_empty() => Ok(None),
            Ok(secret) => Ok(Some(secret)),
            Err(store::KeyringError::NoEntry) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    })
    .await
}

pub async fn load_required_api_key(
    teams_account: &Account,
    key_id: &str,
) -> Result<String, String> {
    match load_api_key(teams_account, key_id).await? {
        Some(key) => Ok(key),
        None => Err(app_base::ui_locale::tr(
            "settings.general.translation_api_key_missing",
        )),
    }
}

pub async fn save_api_key(teams_account: &Account, api_key: &str) -> Result<String, String> {
    let key = api_key.trim().to_owned();
    if key.is_empty() {
        return Err("API key is empty".to_owned());
    }
    let key_id = uuid::Uuid::new_v4().to_string();
    let name = entry_name(teams_account, &key_id);
    spawn_blocking(move || {
        let entry = store::keyring_entry(SERVICE, &name).map_err(|error| error.to_string())?;
        entry
            .set_password(&key)
            .map_err(|error| error.to_string())?;
        Ok(key_id)
    })
    .await
}

pub async fn delete_api_key(teams_account: &Account, key_id: &str) -> Result<(), String> {
    let teams_account = teams_account.clone();
    let key_id = key_id.to_owned();
    tokio::task::spawn_blocking(move || delete_api_key_blocking(&teams_account, &key_id))
        .await
        .map_err(|error| error.to_string())?
}

pub fn delete_api_key_blocking(teams_account: &Account, key_id: &str) -> Result<(), String> {
    let _turn = store::keyring_lock();
    let name = entry_name(teams_account, key_id);
    let entry = store::keyring_entry(SERVICE, &name).map_err(|error| error.to_string())?;
    match entry.delete_credential() {
        Ok(()) | Err(store::KeyringError::NoEntry) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

async fn spawn_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    // Keep the keyring lock inside spawn_blocking so a cancelled caller cannot drop it early.
    tokio::task::spawn_blocking(|| {
        let _turn = store::keyring_lock();
        work()
    })
    .await
    .map_err(|error| error.to_string())?
}

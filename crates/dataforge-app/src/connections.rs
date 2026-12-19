//! The saved-connection list: the one owner of connection settings and
//! passwords in the app. Views read it and call its methods; they never touch
//! the store or the keyring themselves.
//!
//! SQLite and keyring calls block (a keyring read can even wait on a macOS
//! permission prompt), so every one runs on the background executor.

use std::sync::{Arc, Mutex};

use dataforge_core::{ConnectionConfig, ConnectionId, PasswordMode};
use dataforge_store::{SecretStore, Store};
use gpui_kit::*;

/// What to do with the stored password when saving a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordChange {
    /// Leave whatever is stored alone.
    Keep,
    /// Store this password.
    Set(String),
}

pub struct Connections {
    store: Arc<Mutex<Store>>,
    secrets: Arc<dyn SecretStore>,
    items: Vec<ConnectionConfig>,
    loaded: bool,
    load_error: Option<SharedString>,
}

impl Connections {
    pub fn new(store: Store, secrets: Arc<dyn SecretStore>, cx: &mut Context<Self>) -> Self {
        let this = Self {
            store: Arc::new(Mutex::new(store)),
            secrets,
            items: Vec::new(),
            loaded: false,
            load_error: None,
        };
        this.reload(cx);
        this
    }

    fn reload(&self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let load = cx.background_spawn(async move { store.lock().unwrap().connections() });
        cx.spawn(async move |this, cx| {
            let result = load.await;
            this.update(cx, |this, cx| {
                this.loaded = true;
                match result {
                    Ok(items) => {
                        this.items = items;
                        this.load_error = None;
                    }
                    Err(err) => this.load_error = Some(err.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The local store, shared with the query history.
    pub(crate) fn store(&self) -> Arc<Mutex<Store>> {
        self.store.clone()
    }

    /// Saved connections, in display order.
    pub fn items(&self) -> &[ConnectionConfig] {
        &self.items
    }

    pub fn get(&self, id: ConnectionId) -> Option<&ConnectionConfig> {
        self.items.iter().find(|item| item.id == id)
    }

    /// False until the first read from disk finishes.
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    pub fn load_error(&self) -> Option<&SharedString> {
        self.load_error.as_ref()
    }

    /// The stored password for `id`, if the connection keeps one.
    pub fn password(&self, id: ConnectionId, cx: &App) -> Task<Result<Option<String>, String>> {
        let secrets = self.secrets.clone();
        cx.background_spawn(async move { secrets.get(id).map_err(|err| err.to_string()) })
    }

    /// Insert or update `config`, and apply `password` to the keyring.
    ///
    /// A connection switched to "ask every time" has its stored password
    /// removed, so a password never lingers in the keyring unexpectedly.
    pub fn save(
        &mut self,
        config: ConnectionConfig,
        password: PasswordChange,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        let store = self.store.clone();
        let secrets = self.secrets.clone();
        let saved = config.clone();
        let write = cx.background_spawn(async move {
            match (config.password_mode, password) {
                (PasswordMode::Keyring, PasswordChange::Set(password)) => secrets
                    .set(config.id, &password)
                    .map_err(|err| err.to_string())?,
                (PasswordMode::Keyring, PasswordChange::Keep) => {}
                (PasswordMode::AskEveryTime, _) => {
                    secrets.delete(config.id).map_err(|err| err.to_string())?
                }
            }
            store
                .lock()
                .unwrap()
                .save_connection(&config)
                .map_err(|err| err.to_string())
        });
        cx.spawn(async move |this, cx| {
            write.await?;
            this.update(cx, |this, cx| {
                match this.items.iter_mut().find(|item| item.id == saved.id) {
                    Some(existing) => *existing = saved,
                    None => this.items.push(saved),
                }
                cx.notify();
            })
            .map_err(|err| err.to_string())
        })
    }

    /// Store `password` for `id` after it proved right. Only logs a failure:
    /// the user is already connected, and will simply be asked again.
    pub fn remember_password(&self, id: ConnectionId, password: String, cx: &App) {
        let secrets = self.secrets.clone();
        cx.background_spawn(async move {
            if let Err(err) = secrets.set(id, &password) {
                tracing::warn!("saving password for {id}: {err}");
            }
        })
        .detach();
    }

    /// Remove a connection and its stored password.
    pub fn delete(&mut self, id: ConnectionId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let store = self.store.clone();
        let secrets = self.secrets.clone();
        let remove = cx.background_spawn(async move {
            store
                .lock()
                .unwrap()
                .delete_connection(id)
                .map_err(|err| err.to_string())?;
            // The settings are gone either way; a keyring failure here only
            // leaves an orphaned secret, which must not block the delete.
            if let Err(err) = secrets.delete(id) {
                tracing::warn!("removing password for {id}: {err}");
            }
            Ok::<(), String>(())
        });
        cx.spawn(async move |this, cx| {
            remove.await?;
            this.update(cx, |this, cx| {
                this.items.retain(|item| item.id != id);
                cx.notify();
            })
            .map_err(|err| err.to_string())
        })
    }
}

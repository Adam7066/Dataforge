//! Password storage, kept apart from the SQLite file so a copied or synced
//! settings file never carries credentials.

use std::{collections::HashMap, sync::Mutex};

use dataforge_core::ConnectionId;
use rust_i18n::t;

const SERVICE: &str = "dataforge";

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("{}", t!("store.keyring_unavailable", error = .0))]
    Unavailable(String),
    #[error("{}", t!("store.keyring", error = .0))]
    Other(String),
}

/// Where connection passwords live, keyed by connection id.
pub trait SecretStore: Send + Sync {
    /// The stored password, or `None` when there is none.
    fn get(&self, id: ConnectionId) -> Result<Option<String>, SecretError>;
    fn set(&self, id: ConnectionId, password: &str) -> Result<(), SecretError>;
    /// Remove the password. Removing one that does not exist is not an error.
    fn delete(&self, id: ConnectionId) -> Result<(), SecretError>;
}

/// The OS keyring: Keychain on macOS, Credential Manager on Windows, Secret
/// Service on Linux.
#[derive(Default)]
pub struct KeyringSecrets;

impl KeyringSecrets {
    fn entry(id: ConnectionId) -> Result<keyring::Entry, SecretError> {
        keyring::Entry::new(SERVICE, &id.to_string()).map_err(map_error)
    }
}

fn map_error(error: keyring::Error) -> SecretError {
    match error {
        keyring::Error::NoStorageAccess(_) | keyring::Error::NoDefaultStore => {
            SecretError::Unavailable(error.to_string())
        }
        other => SecretError::Other(other.to_string()),
    }
}

impl SecretStore for KeyringSecrets {
    fn get(&self, id: ConnectionId) -> Result<Option<String>, SecretError> {
        match Self::entry(id)?.get_password() {
            Ok(password) => Ok(Some(password)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(map_error(error)),
        }
    }

    fn set(&self, id: ConnectionId, password: &str) -> Result<(), SecretError> {
        Self::entry(id)?.set_password(password).map_err(map_error)
    }

    fn delete(&self, id: ConnectionId) -> Result<(), SecretError> {
        match Self::entry(id)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(map_error(error)),
        }
    }
}

/// In-memory secrets for tests and for running without a keyring.
#[derive(Default)]
pub struct MemorySecrets {
    passwords: Mutex<HashMap<ConnectionId, String>>,
}

impl SecretStore for MemorySecrets {
    fn get(&self, id: ConnectionId) -> Result<Option<String>, SecretError> {
        Ok(self.passwords.lock().unwrap().get(&id).cloned())
    }

    fn set(&self, id: ConnectionId, password: &str) -> Result<(), SecretError> {
        self.passwords
            .lock()
            .unwrap()
            .insert(id, password.to_owned());
        Ok(())
    }

    fn delete(&self, id: ConnectionId) -> Result<(), SecretError> {
        self.passwords.lock().unwrap().remove(&id);
        Ok(())
    }
}

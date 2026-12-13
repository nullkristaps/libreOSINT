//! API key vault backed by the OS keychain (`keyring` crate: macOS Keychain, Windows Credential Manager,
//! Secret Service on Linux). A transform receives only the keys its manifest entry lists in `requires_keys`,
//! as `OSINT_KEY_<NAME>` environment variables. Keys are never written to `.case` files or sent to the UI.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::error::{AppError, AppResult};

/// Keychain service name under which all keys are stored.
pub const KEYCHAIN_SERVICE: &str = "dev.libreosint.app";
const MAX_KEY_LEN: usize = 8192;

/// Where API keys live. The keychain in the app; an in-memory map in tests.
pub trait SecretStore: Send + Sync {
    fn get(&self, name: &str) -> AppResult<Option<String>>;
    fn set(&self, name: &str, value: &str) -> AppResult<()>;
    /// Removing a key that is not stored is not an error.
    fn delete(&self, name: &str) -> AppResult<()>;
}

/// Key names as in manifests: `SHODAN`, `HIBP_API_KEY` (upper case, digits, `_`; starts with a letter).
pub fn validate_key_name(name: &str) -> AppResult<()> {
    let ok = name.len() <= 64
        && name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if ok {
        Ok(())
    } else {
        Err(AppError::InvalidInput(format!("invalid API key name {name:?}: use A–Z, 0–9 and _ and start with a letter")))
    }
}

/// Environment variable a transform reads the key from (`Transform.api_key(name)` in `osint_transform.py`).
pub fn env_var(name: &str) -> String {
    format!("OSINT_KEY_{name}")
}

/// Check a key value from the UI: trimmed, non-empty, one line.
pub fn clean_value(value: &str) -> AppResult<String> {
    let v = value.trim();
    if v.is_empty() {
        return Err(AppError::InvalidInput("the API key is empty".into()));
    }
    if v.len() > MAX_KEY_LEN || v.contains(['\n', '\r', '\0']) {
        return Err(AppError::InvalidInput("the API key must be a single line".into()));
    }
    Ok(v.to_owned())
}

/// The OS keychain.
pub struct Keychain;

impl Keychain {
    fn entry(name: &str) -> AppResult<keyring::Entry> {
        validate_key_name(name)?;
        keyring::Entry::new(KEYCHAIN_SERVICE, name).map_err(keychain_err)
    }
}

fn keychain_err(e: keyring::Error) -> AppError {
    AppError::Unavailable(format!("the system keychain is unavailable: {e}"))
}

impl SecretStore for Keychain {
    fn get(&self, name: &str) -> AppResult<Option<String>> {
        match Self::entry(name)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(keychain_err(e)),
        }
    }

    fn set(&self, name: &str, value: &str) -> AppResult<()> {
        Self::entry(name)?.set_password(value).map_err(keychain_err)
    }

    fn delete(&self, name: &str) -> AppResult<()> {
        match Self::entry(name)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(keychain_err(e)),
        }
    }
}

/// In-memory store, for tests.
#[derive(Default)]
pub struct MemoryStore(Mutex<HashMap<String, String>>);

impl SecretStore for MemoryStore {
    fn get(&self, name: &str) -> AppResult<Option<String>> {
        Ok(self.0.lock().unwrap().get(name).cloned())
    }

    fn set(&self, name: &str, value: &str) -> AppResult<()> {
        validate_key_name(name)?;
        self.0.lock().unwrap().insert(name.into(), value.into());
        Ok(())
    }

    fn delete(&self, name: &str) -> AppResult<()> {
        self.0.lock().unwrap().remove(name);
        Ok(())
    }
}

/// Look up every key in `names`. Missing ones are reported together, so the UI can say what to add.
pub fn resolve(store: &dyn SecretStore, names: &[String]) -> AppResult<Vec<(String, String)>> {
    let mut found = Vec::with_capacity(names.len());
    let mut missing = Vec::new();
    for name in names {
        validate_key_name(name)?;
        match store.get(name)? {
            Some(v) if !v.is_empty() => found.push((env_var(name), v)),
            _ => missing.push(name.as_str()),
        }
    }
    if missing.is_empty() {
        Ok(found)
    } else {
        Err(AppError::InvalidInput(format!(
            "this lookup needs the API key{} {}; add {} in Settings ▸ API keys",
            if missing.len() == 1 { "" } else { "s" },
            missing.join(", "),
            if missing.len() == 1 { "it" } else { "them" }
        )))
    }
}

/// Look up the keys in `names` that are stored; missing ones are skipped (for `optional_keys`).
pub fn resolve_optional(store: &dyn SecretStore, names: &[String]) -> AppResult<Vec<(String, String)>> {
    let mut found = Vec::new();
    for name in names {
        validate_key_name(name)?;
        if let Some(v) = store.get(name)?.filter(|v| !v.is_empty()) {
            found.push((env_var(name), v));
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names() {
        for ok in ["SHODAN", "HIBP_API_KEY", "V2"] {
            assert!(validate_key_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "shodan", "2FA", "A-B", "A B", &"A".repeat(65)] {
            assert!(validate_key_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn values_are_trimmed_single_lines() {
        assert_eq!(clean_value("  abc \n").unwrap(), "abc");
        assert!(clean_value("   ").is_err());
        assert!(clean_value("a\nb").is_err());
    }

    /// Round trip through the real OS keychain (not run by default: it touches the user's keychain).
    /// `cargo test -- --ignored keychain_round_trip`
    #[test]
    #[ignore]
    fn keychain_round_trip() {
        let name = "LIBREOSINT_SELFTEST";
        Keychain.delete(name).unwrap();
        assert_eq!(Keychain.get(name).unwrap(), None);
        Keychain.set(name, "v1").unwrap();
        assert_eq!(Keychain.get(name).unwrap().as_deref(), Some("v1"));
        Keychain.delete(name).unwrap();
        assert_eq!(Keychain.get(name).unwrap(), None);
    }

    #[test]
    fn resolve_reports_every_missing_key() {
        let store = MemoryStore::default();
        store.set("ONE", "1").unwrap();
        let ok = resolve(&store, &["ONE".into()]).unwrap();
        assert_eq!(ok, vec![("OSINT_KEY_ONE".to_string(), "1".to_string())]);
        let err = resolve(&store, &["ONE".into(), "TWO".into(), "THREE".into()]).unwrap_err().to_string();
        assert!(err.contains("TWO, THREE") && err.contains("Settings"), "{err}");
        let optional = resolve_optional(&store, &["ONE".into(), "TWO".into()]).unwrap();
        assert_eq!(optional, vec![("OSINT_KEY_ONE".to_string(), "1".to_string())]);
        store.delete("ONE").unwrap();
        store.delete("ONE").unwrap();
        assert!(resolve(&store, &["ONE".into()]).is_err());
    }
}

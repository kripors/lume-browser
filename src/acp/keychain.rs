//! API key storage in the macOS Keychain (service `lume-api`, account =
//! `ApiConnection::key_account`). Callers must run every access off the main thread, because
//! macOS may show an authorization prompt.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Deserializer};

#[allow(dead_code)] // Used by MacKeychain in non-test macOS builds.
pub const SERVICE: &str = "lume-api";

/// An API key kept in memory only as long as needed. Never serialized, never
/// printed in `Debug`, and wiped on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretKey(String);

impl SecretKey {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretKey([REDACTED])")
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        // SAFETY: zeroing UTF-8 bytes to all-zero NULs produces valid UTF-8.
        let bytes = unsafe { self.0.as_bytes_mut() };
        for byte in bytes {
            unsafe {
                std::ptr::write_volatile(byte, 0);
            }
        }
    }
}

impl<'de> Deserialize<'de> for SecretKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self)
    }
}

/// Keychain failure (user denied the prompt, Keychain locked, or OS error).
/// Never holds secret text or raw OS details that could leak to UI/logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeychainError {
    Unavailable,
}

/// Small seam so tests never touch the user's real macOS Keychain.
pub trait KeyStore: Send + Sync {
    /// Returns `Ok(None)` when no key is stored for `account`, and
    /// `Err(KeychainError::Unavailable)` when access was denied or failed.
    fn get(&self, account: &str) -> Result<Option<SecretKey>, KeychainError>;

    /// Existence check without reading the secret when the backend supports it.
    fn has(&self, account: &str) -> Result<bool, KeychainError> {
        self.get(account).map(|v| v.is_some())
    }

    fn set(&self, account: &str, secret: &SecretKey) -> Result<(), KeychainError>;

    /// Idempotent: deleting a missing entry succeeds.
    fn delete(&self, account: &str) -> Result<(), KeychainError>;
}

#[cfg(target_os = "macos")]
#[allow(dead_code)] // Used by MacKeychain in non-test macOS builds.
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

#[cfg(target_os = "macos")]
#[allow(dead_code)] // Constructed only in non-test builds so tests never hit Keychain.
pub struct MacKeychain;

#[cfg(target_os = "macos")]
impl KeyStore for MacKeychain {
    fn get(&self, account: &str) -> Result<Option<SecretKey>, KeychainError> {
        use security_framework::passwords::{PasswordOptions, generic_password};
        match generic_password(PasswordOptions::new_generic_password(SERVICE, account)) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes).map_err(|_| KeychainError::Unavailable)?;
                Ok(Some(SecretKey::new(text)))
            }
            Err(err) if err.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
            Err(_) => Err(KeychainError::Unavailable),
        }
    }

    fn has(&self, account: &str) -> Result<bool, KeychainError> {
        use security_framework::item::{ItemClass, ItemSearchOptions};
        let mut opts = ItemSearchOptions::new();
        opts.class(ItemClass::generic_password())
            .service(SERVICE)
            .account(account)
            .load_attributes(true);
        match opts.search() {
            Ok(results) => Ok(!results.is_empty()),
            Err(err) if err.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(false),
            Err(_) => Err(KeychainError::Unavailable),
        }
    }

    fn set(&self, account: &str, secret: &SecretKey) -> Result<(), KeychainError> {
        security_framework::passwords::set_generic_password(
            SERVICE,
            account,
            secret.expose().as_bytes(),
        )
        .map_err(|_| KeychainError::Unavailable)
    }

    fn delete(&self, account: &str) -> Result<(), KeychainError> {
        match security_framework::passwords::delete_generic_password(SERVICE, account) {
            Ok(()) => Ok(()),
            Err(err) if err.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
            Err(_) => Err(KeychainError::Unavailable),
        }
    }
}

/// In-memory key store for tests (and non-macOS builds).
#[derive(Default)]
pub struct MemoryKeyStore {
    items: Mutex<HashMap<String, SecretKey>>,
    fail_reads: AtomicBool,
    fail_writes: AtomicBool,
    fail_deletes: AtomicBool,
}

impl MemoryKeyStore {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)]
    pub fn set_fail_reads(&self, fail: bool) {
        self.fail_reads.store(fail, Ordering::SeqCst);
    }

    #[allow(dead_code)]
    pub fn set_fail_writes(&self, fail: bool) {
        self.fail_writes.store(fail, Ordering::SeqCst);
    }

    #[allow(dead_code)]
    pub fn set_fail_deletes(&self, fail: bool) {
        self.fail_deletes.store(fail, Ordering::SeqCst);
    }
}

impl fmt::Debug for MemoryKeyStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.items.lock().unwrap_or_else(|e| e.into_inner()).len();
        f.debug_struct("MemoryKeyStore")
            .field("count", &count)
            .finish()
    }
}

impl KeyStore for MemoryKeyStore {
    fn get(&self, account: &str) -> Result<Option<SecretKey>, KeychainError> {
        if self.fail_reads.load(Ordering::SeqCst) {
            return Err(KeychainError::Unavailable);
        }
        Ok(self
            .items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(account)
            .cloned())
    }

    fn set(&self, account: &str, secret: &SecretKey) -> Result<(), KeychainError> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(KeychainError::Unavailable);
        }
        self.items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account.to_string(), secret.clone());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), KeychainError> {
        if self.fail_deletes.load(Ordering::SeqCst) {
            return Err(KeychainError::Unavailable);
        }
        self.items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account);
        Ok(())
    }
}

/// Process default key store. Tests never touch the real macOS Keychain.
pub fn default_key_store() -> Arc<dyn KeyStore> {
    #[cfg(all(target_os = "macos", not(test)))]
    {
        Arc::new(MacKeychain)
    }
    #[cfg(any(not(target_os = "macos"), test))]
    {
        static TEST_STORE: std::sync::OnceLock<Arc<MemoryKeyStore>> = std::sync::OnceLock::new();
        TEST_STORE
            .get_or_init(|| Arc::new(MemoryKeyStore::new()))
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_key_debug_is_redacted() {
        assert_eq!(SERVICE, "lume-api");
        let key = SecretKey::new("sk-top-secret-12345".into());
        let dbg = format!("{key:?}");
        assert!(
            !dbg.contains("sk-top-secret-12345"),
            "leaked in Debug: {dbg}"
        );
        assert!(dbg.contains("REDACTED"), "{dbg}");

        let store = MemoryKeyStore::new();
        store.set("api-1", &key).unwrap();
        let store_dbg = format!("{store:?}");
        assert!(!store_dbg.contains("sk-top-secret-12345"), "{store_dbg}");
    }

    #[test]
    fn memory_key_store_crud_and_errors() {
        let store = MemoryKeyStore::new();
        assert_eq!(store.get("api-a"), Ok(None));
        assert_eq!(store.has("api-a"), Ok(false));
        store.delete("api-a").unwrap(); // deleting missing is ok

        store.set("api-a", &SecretKey::new("k1".into())).unwrap();
        assert_eq!(store.has("api-a"), Ok(true));
        assert_eq!(store.get("api-a").unwrap().unwrap().expose(), "k1");

        store.set_fail_reads(true);
        assert_eq!(store.get("api-a"), Err(KeychainError::Unavailable));
        store.set_fail_reads(false);

        store.set_fail_writes(true);
        assert_eq!(
            store.set("api-a", &SecretKey::new("k2".into())),
            Err(KeychainError::Unavailable)
        );
        store.set_fail_writes(false);

        store.delete("api-a").unwrap();
        assert_eq!(store.get("api-a"), Ok(None));
    }
}

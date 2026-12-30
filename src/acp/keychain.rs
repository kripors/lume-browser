//! API key storage in the OS credential store (macOS Keychain service
//! `lume-api` / Windows Credential Manager target `lume-api:<account>`,
//! where account = `ApiConnection::key_account`). Callers must run every
//! access off the main thread, because the OS may show an authorization prompt.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Deserializer};

#[allow(dead_code)] // Used by MacKeychain / WindowsCredentialStore in non-test builds.
pub const SERVICE: &str = "lume-api";

#[cfg(any(target_os = "windows", test))]
fn wipe_bytes(bytes: &mut [u8]) {
    for byte in bytes {
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

#[cfg(any(target_os = "windows", test))]
fn windows_target_name(account: &str) -> Result<String, KeychainError> {
    if account.is_empty() || account.contains('\0') {
        return Err(KeychainError::Unavailable);
    }
    Ok(format!("{SERVICE}:{account}"))
}

#[cfg(target_os = "windows")]
#[allow(dead_code)] // Used by WindowsCredentialStore in non-test builds.
struct ZeroOnDrop(Vec<u8>);

#[cfg(target_os = "windows")]
impl Drop for ZeroOnDrop {
    fn drop(&mut self) {
        wipe_bytes(&mut self.0);
    }
}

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

#[cfg(target_os = "windows")]
#[allow(dead_code)] // Constructed only in non-test builds so tests never hit Credential Manager.
pub struct WindowsCredentialStore;

#[cfg(target_os = "windows")]
impl WindowsCredentialStore {
    #[allow(dead_code)] // Used by KeyStore impl in non-test builds.
    fn encode_wide(s: &str) -> Result<Vec<u16>, KeychainError> {
        if s.contains('\0') {
            return Err(KeychainError::Unavailable);
        }
        Ok(s.encode_utf16().chain(std::iter::once(0)).collect())
    }
}

#[cfg(target_os = "windows")]
#[allow(dead_code)] // Used by KeyStore impl in non-test builds.
struct CredGuard(*mut windows::Win32::Security::Credentials::CREDENTIALW);

#[cfg(target_os = "windows")]
impl Drop for CredGuard {
    fn drop(&mut self) {
        use windows::Win32::Security::Credentials::CredFree;
        if !self.0.is_null() {
            unsafe {
                let cred = &*self.0;
                if !cred.CredentialBlob.is_null() && cred.CredentialBlobSize > 0 {
                    let slice = std::slice::from_raw_parts_mut(
                        cred.CredentialBlob,
                        cred.CredentialBlobSize as usize,
                    );
                    wipe_bytes(slice);
                }
                CredFree(self.0 as *const std::ffi::c_void);
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl KeyStore for WindowsCredentialStore {
    fn get(&self, account: &str) -> Result<Option<SecretKey>, KeychainError> {
        use windows::Win32::Foundation::ERROR_NOT_FOUND;
        use windows::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CREDENTIALW, CredReadW};
        use windows::core::PCWSTR;

        let target = Self::encode_wide(&windows_target_name(account)?)?;
        let mut cred_ptr: *mut CREDENTIALW = std::ptr::null_mut();
        let res = unsafe {
            CredReadW(
                PCWSTR(target.as_ptr()),
                CRED_TYPE_GENERIC,
                Some(0),
                &mut cred_ptr,
            )
        };
        match res {
            Ok(()) => {
                let guard = CredGuard(cred_ptr);
                let mut raw = ZeroOnDrop(unsafe {
                    let cred = &*guard.0;
                    if cred.CredentialBlob.is_null() || cred.CredentialBlobSize == 0 {
                        Vec::new()
                    } else {
                        std::slice::from_raw_parts(
                            cred.CredentialBlob,
                            cred.CredentialBlobSize as usize,
                        )
                        .to_vec()
                    }
                });
                drop(guard);
                let bytes = std::mem::take(&mut raw.0);
                match String::from_utf8(bytes) {
                    Ok(text) => Ok(Some(SecretKey::new(text))),
                    Err(e) => {
                        let mut bad = e.into_bytes();
                        wipe_bytes(&mut bad);
                        Err(KeychainError::Unavailable)
                    }
                }
            }
            Err(err) if err.code() == ERROR_NOT_FOUND.to_hresult() => Ok(None),
            Err(_) => Err(KeychainError::Unavailable),
        }
    }

    fn has(&self, account: &str) -> Result<bool, KeychainError> {
        use windows::Win32::Foundation::ERROR_NOT_FOUND;
        use windows::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CREDENTIALW, CredReadW};
        use windows::core::PCWSTR;

        let target = Self::encode_wide(&windows_target_name(account)?)?;
        let mut cred_ptr: *mut CREDENTIALW = std::ptr::null_mut();
        let res = unsafe {
            CredReadW(
                PCWSTR(target.as_ptr()),
                CRED_TYPE_GENERIC,
                Some(0),
                &mut cred_ptr,
            )
        };
        match res {
            Ok(()) => {
                let _guard = CredGuard(cred_ptr);
                Ok(true)
            }
            Err(err) if err.code() == ERROR_NOT_FOUND.to_hresult() => Ok(false),
            Err(_) => Err(KeychainError::Unavailable),
        }
    }

    fn set(&self, account: &str, secret: &SecretKey) -> Result<(), KeychainError> {
        use windows::Win32::Security::Credentials::{
            CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredWriteW,
        };
        use windows::core::PWSTR;

        let mut target = Self::encode_wide(&windows_target_name(account)?)?;
        let mut user = Self::encode_wide(account)?;
        let mut blob = ZeroOnDrop(secret.expose().as_bytes().to_vec());
        let blob_len = u32::try_from(blob.0.len()).map_err(|_| KeychainError::Unavailable)?;
        let blob_ptr = if blob.0.is_empty() {
            std::ptr::null_mut()
        } else {
            blob.0.as_mut_ptr()
        };
        let cred = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target.as_mut_ptr()),
            CredentialBlobSize: blob_len,
            CredentialBlob: blob_ptr,
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: PWSTR(user.as_mut_ptr()),
            ..Default::default()
        };
        unsafe { CredWriteW(&cred, 0) }.map_err(|_| KeychainError::Unavailable)
    }

    fn delete(&self, account: &str) -> Result<(), KeychainError> {
        use windows::Win32::Foundation::ERROR_NOT_FOUND;
        use windows::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CredDeleteW};
        use windows::core::PCWSTR;

        let target = Self::encode_wide(&windows_target_name(account)?)?;
        match unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, Some(0)) } {
            Ok(()) => Ok(()),
            Err(err) if err.code() == ERROR_NOT_FOUND.to_hresult() => Ok(()),
            Err(_) => Err(KeychainError::Unavailable),
        }
    }
}

#[cfg(all(not(any(target_os = "macos", target_os = "windows")), not(test)))]
struct UnavailableKeyStore;

#[cfg(all(not(any(target_os = "macos", target_os = "windows")), not(test)))]
impl KeyStore for UnavailableKeyStore {
    fn get(&self, _account: &str) -> Result<Option<SecretKey>, KeychainError> {
        Err(KeychainError::Unavailable)
    }

    fn set(&self, _account: &str, _secret: &SecretKey) -> Result<(), KeychainError> {
        Err(KeychainError::Unavailable)
    }

    fn delete(&self, _account: &str) -> Result<(), KeychainError> {
        Err(KeychainError::Unavailable)
    }
}

/// In-memory key store for tests only. Never used in production builds.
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

/// Process default key store. Production uses the OS credential store
/// (`MacKeychain` on macOS, `WindowsCredentialStore` on Windows). Tests never
/// touch the real store.
pub fn default_key_store() -> Arc<dyn KeyStore> {
    #[cfg(all(target_os = "macos", not(test)))]
    {
        Arc::new(MacKeychain)
    }
    #[cfg(all(target_os = "windows", not(test)))]
    {
        Arc::new(WindowsCredentialStore)
    }
    #[cfg(all(not(any(target_os = "macos", target_os = "windows")), not(test)))]
    {
        Arc::new(UnavailableKeyStore)
    }
    #[cfg(test)]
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

    #[test]
    fn windows_target_name_and_wipe_contract() {
        assert_eq!(
            windows_target_name("conn-123"),
            Ok("lume-api:conn-123".to_string())
        );
        assert_eq!(windows_target_name(""), Err(KeychainError::Unavailable));
        assert_eq!(
            windows_target_name("bad\0acct"),
            Err(KeychainError::Unavailable)
        );

        let mut buf = b"sk-secret-value".to_vec();
        wipe_bytes(&mut buf);
        assert!(buf.iter().all(|&b| b == 0));

        // default_key_store in tests stays in-memory and obeys the full KeyStore contract.
        let default_store = default_key_store();
        let acct = format!("contract-test-{}", uuid::Uuid::new_v4());
        assert_eq!(default_store.get(&acct), Ok(None));
        assert_eq!(default_store.has(&acct), Ok(false));
        assert_eq!(default_store.delete(&acct), Ok(()));
        default_store
            .set(&acct, &SecretKey::new("sk-contract".into()))
            .unwrap();
        assert_eq!(default_store.has(&acct), Ok(true));
        assert_eq!(
            default_store.get(&acct).unwrap().unwrap().expose(),
            "sk-contract"
        );
        default_store.delete(&acct).unwrap();
        assert_eq!(default_store.get(&acct), Ok(None));
    }
}

//! API keys in the login Keychain, and the credential form's draft. Ported
//! from `KeychainDraft.swift` and `KeychainWrite.swift`.
//!
//! Keys are generic passwords (service `io.github.lewis-spruce.rustfall`, account = the env
//! var name). They are never read back into the UI, only "Saved in
//! Keychain", never written to files, and read only to hand them to the
//! brain process the app starts. `RUSTFALL_KEYCHAIN_SERVICE` points tests at
//! a throwaway service.

use std::collections::HashMap;

/// Editable state of a credential form. The submitted text is kept until the
/// Keychain accepts the replacement, so a failed save can be retried.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeychainDraft {
    pub value: String,
    replacing: bool,
    save_failed: bool,
}

impl KeychainDraft {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn replacing(&self) -> bool {
        self.replacing
    }
    pub fn save_failed(&self) -> bool {
        self.save_failed
    }
    pub fn can_save(&self) -> bool {
        !self.value.trim().is_empty()
    }
    pub fn begin_replacement(&mut self) {
        self.replacing = true;
        self.save_failed = false;
    }
    /// Persist the trimmed value; on success the draft is cleared.
    pub fn save(&mut self, persist: impl FnOnce(&str) -> bool) -> bool {
        let key = self.value.trim().to_string();
        if key.is_empty() {
            return false;
        }
        if !persist(&key) {
            self.save_failed = true;
            return false;
        }
        *self = KeychainDraft::default();
        true
    }
}

/// `errSecItemNotFound`.
pub const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

/// Update first; insert only when there was nothing to update.
pub fn save_with(update: impl FnOnce() -> i32, insert: impl FnOnce() -> i32) -> bool {
    match update() {
        ERR_SEC_ITEM_NOT_FOUND => insert() == 0,
        status => status == 0,
    }
}

/// The saved keys for `accounts` as env var name -> value; missing and empty skipped.
pub fn keys_for(
    accounts: &[&str],
    read: impl Fn(&str) -> Option<String>,
) -> HashMap<String, String> {
    accounts
        .iter()
        .filter_map(|a| {
            read(a)
                .filter(|v| !v.is_empty())
                .map(|v| (a.to_string(), v))
        })
        .collect()
}

pub const DEFAULT_SERVICE: &str = "io.github.lewis-spruce.rustfall";

/// The Keychain service: `RUSTFALL_KEYCHAIN_SERVICE` or the app's.
pub fn default_service() -> String {
    std::env::var("RUSTFALL_KEYCHAIN_SERVICE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_SERVICE.into())
}

/// The login Keychain, one service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeychainStore {
    pub service: String,
}

impl Default for KeychainStore {
    fn default() -> Self {
        KeychainStore {
            service: default_service(),
        }
    }
}

#[cfg(target_os = "macos")]
impl KeychainStore {
    pub fn new(service: &str) -> Self {
        KeychainStore {
            service: service.into(),
        }
    }

    pub fn save(&self, value: &str, account: &str) -> bool {
        security_framework::passwords::set_generic_password(
            &self.service,
            account,
            value.as_bytes(),
        )
        .is_ok()
    }

    /// Only for handing the key to the brain process the app starts.
    pub fn read(&self, account: &str) -> Option<String> {
        let bytes =
            security_framework::passwords::get_generic_password(&self.service, account).ok()?;
        String::from_utf8(bytes).ok()
    }

    /// Whether a key is saved, without reading its value.
    pub fn has(&self, account: &str) -> bool {
        use security_framework::item::{ItemClass, ItemSearchOptions};
        ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(&self.service)
            .account(account)
            .load_attributes(true)
            .search()
            .is_ok_and(|r| !r.is_empty())
    }

    pub fn delete(&self, account: &str) -> bool {
        security_framework::passwords::delete_generic_password(&self.service, account).is_ok()
    }

    pub fn keys(&self, accounts: &[&str]) -> HashMap<String, String> {
        keys_for(accounts, |a| self.read(a))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_key_replacement_keeps_the_draft_for_retry() {
        let mut draft = KeychainDraft::new();
        draft.begin_replacement();
        draft.value = " example-value ".into();
        assert!(draft.replacing());
        assert!(!draft.save(|_| false));
        assert!(draft.replacing() && draft.save_failed());
        assert_eq!(draft.value, " example-value ");
        let mut written = String::new();
        assert!(draft.save(|k| {
            written = k.to_string();
            true
        }));
        assert_eq!(written, "example-value");
        assert!(!draft.replacing() && !draft.save_failed() && draft.value.is_empty());
    }

    #[test]
    fn whitespace_is_not_sent_to_the_keychain() {
        let mut draft = KeychainDraft {
            value: " \n".into(),
            ..Default::default()
        };
        assert!(!draft.can_save());
        assert!(!draft.save(|_| panic!("whitespace-only input reached the save")));
    }

    #[test]
    fn update_then_insert_and_keys_skip_missing_and_empty() {
        assert!(save_with(|| 0, || panic!("no insert after a good update")));
        assert!(save_with(|| ERR_SEC_ITEM_NOT_FOUND, || 0));
        assert!(!save_with(|| ERR_SEC_ITEM_NOT_FOUND, || -1));
        assert!(!save_with(|| -25293, || 0));
        let read = |a: &str| match a {
            "A" => Some("x".to_string()),
            "B" => Some(String::new()),
            _ => None,
        };
        assert_eq!(
            keys_for(&["A", "B", "C"], read),
            HashMap::from([("A".to_string(), "x".to_string())])
        );
    }

    /// Real login Keychain round trip on a throwaway service, deleted in the
    /// same test. Opt in with RUSTFALL_KEYCHAIN_TESTS=1.
    #[cfg(target_os = "macos")]
    #[test]
    fn round_trip_on_a_test_service() {
        if std::env::var("RUSTFALL_KEYCHAIN_TESTS").as_deref() != Ok("1") {
            eprintln!("skipped: set RUSTFALL_KEYCHAIN_TESTS=1 to write to the login Keychain");
            return;
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let store = KeychainStore::new(&format!("io.github.lewis-spruce.rustfall.test.{}.{nanos}", std::process::id()));
        let account = "OPENROUTER_API_KEY";
        assert!(!store.has(account));
        assert!(store.save("sk-or-v1-synthetic-roundtrip", account));
        assert!(
            store.save("sk-or-v1-synthetic-roundtrip-2", account),
            "replaces"
        );
        assert!(store.has(account));
        assert_eq!(
            store.keys(&[account, "OPENAI_API_KEY"]),
            HashMap::from([(
                account.to_string(),
                "sk-or-v1-synthetic-roundtrip-2".to_string()
            )])
        );
        assert!(store.delete(account));
        assert!(!store.has(account));
    }
}

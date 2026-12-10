//! rexdesk's keys in the login Keychain: items of service "rexdesk", one per
//! account. A REXDESK_* environment variable wins over the Keychain, so a
//! secret manager that runs rexdesk with those set needs no item here.

use crate::Result;
use security_framework::passwords;

const SERVICE: &str = "rexdesk";
/// errSecItemNotFound
const NOT_FOUND: i32 = -25300;

pub trait Store {
    fn get(&self, account: &str) -> Result<Option<String>>;
    fn set(&self, account: &str, value: &str) -> Result<()>;
}

/// The user's login Keychain.
pub struct Login;

impl Store for Login {
    fn get(&self, account: &str) -> Result<Option<String>> {
        match passwords::get_generic_password(SERVICE, account) {
            Ok(v) => Ok(Some(String::from_utf8(v).map_err(|_| format!("the Keychain item {SERVICE}/{account} is not text"))?)),
            Err(e) if e.code() == NOT_FOUND => Ok(None),
            Err(e) => Err(format!("the Keychain item {SERVICE}/{account}: {e}").into()),
        }
    }

    fn set(&self, account: &str, value: &str) -> Result<()> {
        passwords::set_generic_password(SERVICE, account, value.as_bytes())
            .map_err(|e| format!("the Keychain item {SERVICE}/{account}: {e}").into())
    }
}

/// An environment variable's value; None when it is not set.
pub fn env(var: &str) -> Option<String> {
    std::env::var(var).ok()
}

/// What the environment gave, else the stored value.
pub fn first(from_env: Option<String>, store: &dyn Store, account: &str) -> Result<Option<String>> {
    match from_env {
        Some(v) => Ok(Some(v)),
        None => store.get(account),
    }
}

/// Stores a new value; an existing one is replaced only with `rotate`.
pub fn store_new(store: &dyn Store, account: &str, value: &str, rotate: bool) -> Result<()> {
    if !rotate && store.get(account)?.is_some() {
        return Err(format!("the Keychain already has {SERVICE}/{account}: --rotate replaces it").into());
    }
    store.set(account, value)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    /// A store of its own, so no test touches the real Keychain.
    #[derive(Default)]
    pub struct Memory(RefCell<BTreeMap<String, String>>);

    impl Store for Memory {
        fn get(&self, account: &str) -> Result<Option<String>> {
            Ok(self.0.borrow().get(account).cloned())
        }
        fn set(&self, account: &str, value: &str) -> Result<()> {
            self.0.borrow_mut().insert(account.into(), value.into());
            Ok(())
        }
    }

    #[test]
    fn the_environment_wins() {
        let m = Memory::default();
        assert_eq!(first(None, &m, "a").unwrap(), None);
        m.set("a", "stored").unwrap();
        assert_eq!(first(None, &m, "a").unwrap().as_deref(), Some("stored"));
        assert_eq!(first(Some("given".into()), &m, "a").unwrap().as_deref(), Some("given"));
    }

    #[test]
    fn a_stored_key_is_replaced_only_when_asked() {
        let m = Memory::default();
        store_new(&m, "a", "one", false).unwrap();
        assert!(store_new(&m, "a", "two", false).unwrap_err().to_string().contains("--rotate"));
        assert_eq!(m.get("a").unwrap().as_deref(), Some("one"));
        store_new(&m, "a", "two", true).unwrap();
        assert_eq!(m.get("a").unwrap().as_deref(), Some("two"));
    }
}

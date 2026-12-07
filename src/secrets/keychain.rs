//! [`Keyring`]s on macOS: generic passwords in the login Keychain.
//!
//! Two services. [`CACHE_SERVICE`]: values read from the store, one item per
//! reference (account `bitwarden://<item>/password`). [`KEYS_SERVICE`]: keys
//! that live only here (`keychain://<name>`, account the name). Written
//! through the Security framework, not the `security` tool, so a value never
//! appears in a command line. The
//! Keychain lets the program that wrote an item read it silently; another
//! one (the CLI reading what the app wrote, or the other way round) gets
//! macOS's "allow access" question once, with "Always Allow".

use super::{Keyring, NoKeyring};

/// The Keychain service of every cached value, as shown in Keychain Access.
pub const CACHE_SERVICE: &str = "sandcastle key cache";
/// The Keychain service of keys that live only in the Keychain.
pub const KEYS_SERVICE: &str = "sandcastle keys";

/// Set to anything to use no cache, for example to test the store itself.
/// Keys that live only in the Keychain are still read.
const DISABLE_ENV: &str = "SANDCASTLE_NO_KEYCHAIN";

pub fn cache() -> Box<dyn Keyring> {
    if std::env::var_os(DISABLE_ENV).is_some() {
        return Box::new(NoKeyring);
    }
    platform(CACHE_SERVICE)
}

pub fn stored() -> Box<dyn Keyring> {
    platform(KEYS_SERVICE)
}

#[cfg(target_os = "macos")]
fn platform(service: &'static str) -> Box<dyn Keyring> {
    Box::new(macos::Keychain { service })
}

#[cfg(not(target_os = "macos"))]
fn platform(_service: &'static str) -> Box<dyn Keyring> {
    Box::new(NoKeyring)
}

#[cfg(target_os = "macos")]
mod macos {
    use anyhow::{anyhow, Result};
    use security_framework::item::{ItemClass, ItemSearchOptions, Limit, SearchResult};
    use security_framework::passwords::{delete_generic_password, get_generic_password, set_generic_password};

    use crate::secrets::{Keyring, Secret};

    pub struct Keychain {
        pub service: &'static str,
    }

    /// The accounts of every item of `service`. Attributes only, so macOS
    /// never asks.
    fn accounts(service: &str, account: Option<&str>) -> Vec<String> {
        let mut search = ItemSearchOptions::new();
        search.class(ItemClass::generic_password()).service(service).load_attributes(true).limit(Limit::All);
        if let Some(account) = account {
            search.account(account);
        }
        let Ok(results) = search.search() else { return Vec::new() };
        results
            .iter()
            .filter_map(|result| match result {
                SearchResult::Dict(_) => result.simplify_dict().and_then(|dict| dict.get("acct").cloned()),
                _ => None,
            })
            .collect()
    }

    impl Keyring for Keychain {
        fn get(&self, name: &str) -> Option<Secret> {
            let bytes = get_generic_password(self.service, name).ok()?;
            let value = String::from_utf8(bytes).ok()?;
            (!value.is_empty()).then(|| Secret::new(value))
        }

        fn has(&self, name: &str) -> bool {
            !accounts(self.service, Some(name)).is_empty()
        }

        fn put(&self, name: &str, value: &Secret) -> Result<()> {
            set_generic_password(self.service, name, value.expose().as_bytes())
                .map_err(|error| anyhow!("could not store a key in the macOS Keychain: {error}"))
        }

        fn forget(&self, name: &str) {
            let _ = delete_generic_password(self.service, name);
        }

        fn forget_all(&self) -> Result<usize> {
            let accounts = accounts(self.service, None);
            for account in &accounts {
                delete_generic_password(self.service, account)
                    .map_err(|error| anyhow!("could not remove a stored key from the macOS Keychain: {error}"))?;
            }
            Ok(accounts.len())
        }

        fn count(&self) -> usize {
            accounts(self.service, None).len()
        }
    }
}

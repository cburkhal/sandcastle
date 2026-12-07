//! The [`KeyCache`] on macOS: generic passwords in the login Keychain.
//!
//! One item per reference: service [`SERVICE`], account the reference itself
//! (`bitwarden://<item>/password`). Written through the Security framework,
//! not the `security` tool, so a value never appears in a command line. The
//! Keychain lets the program that wrote an item read it silently; another
//! one (the CLI reading what the app wrote, or the other way round) gets
//! macOS's "allow access" question once, with "Always Allow".

use super::{KeyCache, NoCache};

/// The Keychain service of every cached value, as shown in Keychain Access.
pub const SERVICE: &str = "sandcastle key cache";

/// Set to anything to use no cache, for example to test the store itself.
const DISABLE_ENV: &str = "SANDCASTLE_NO_KEYCHAIN";

pub fn cache() -> Box<dyn KeyCache> {
    if std::env::var_os(DISABLE_ENV).is_some() {
        return Box::new(NoCache);
    }
    platform()
}

#[cfg(target_os = "macos")]
fn platform() -> Box<dyn KeyCache> {
    Box::new(macos::Keychain)
}

#[cfg(not(target_os = "macos"))]
fn platform() -> Box<dyn KeyCache> {
    Box::new(NoCache)
}

#[cfg(target_os = "macos")]
mod macos {
    use anyhow::{anyhow, Result};
    use security_framework::item::{ItemClass, ItemSearchOptions, Limit, SearchResult};
    use security_framework::passwords::{delete_generic_password, get_generic_password, set_generic_password};

    use super::SERVICE;
    use crate::secrets::{KeyCache, Secret};

    pub struct Keychain;

    /// The accounts (references) of every cached item. Attributes only, so
    /// macOS never asks.
    fn accounts(account: Option<&str>) -> Vec<String> {
        let mut search = ItemSearchOptions::new();
        search.class(ItemClass::generic_password()).service(SERVICE).load_attributes(true).limit(Limit::All);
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

    impl KeyCache for Keychain {
        fn get(&self, reference: &str) -> Option<Secret> {
            let bytes = get_generic_password(SERVICE, reference).ok()?;
            let value = String::from_utf8(bytes).ok()?;
            (!value.is_empty()).then(|| Secret::new(value))
        }

        fn has(&self, reference: &str) -> bool {
            !accounts(Some(reference)).is_empty()
        }

        fn put(&self, reference: &str, value: &Secret) {
            if set_generic_password(SERVICE, reference, value.expose().as_bytes()).is_err() {
                eprintln!("Note: could not keep a key in the macOS Keychain; the next unlock reads it from the vault again.");
            }
        }

        fn forget(&self, reference: &str) {
            let _ = delete_generic_password(SERVICE, reference);
        }

        fn forget_all(&self) -> Result<usize> {
            let accounts = accounts(None);
            for account in &accounts {
                delete_generic_password(SERVICE, account)
                    .map_err(|error| anyhow!("could not remove a stored key from the macOS Keychain: {error}"))?;
            }
            Ok(accounts.len())
        }

        fn count(&self) -> usize {
            accounts(None).len()
        }
    }
}

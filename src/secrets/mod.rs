//! Secrets module: where secret values come from.
//!
//! The core only talks to [`SecretStore`]. The config file holds references
//! such as `bitwarden://<item>/password`, never values. Every reference is
//! resolved once, in the secrets phase at the start of `up`; the values then
//! live in memory only.
//!
//! Values read from the store can be kept in a cache (a [`Keyring`] in the
//! macOS Keychain), so a later session needs neither the master password nor
//! the store's tool. The store stays the source: a value is read from it when
//! the cache has none, or when the cached one was refused (2026-12-07, v0.4.2).
//!
//! `keychain://<name>` references a key that lives only in the Keychain,
//! under its own service, entered in the app's settings or with
//! `sandcastle key set` (v0.5). Like `env://`, it needs no store.

pub mod bitwarden;
pub mod keychain;

use anyhow::{anyhow, bail, Result};

use crate::setup::Requirement;

/// A secret value. It deliberately has no `Debug`, `Display` or `Clone`, so
/// it cannot be printed or copied around by accident.
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Self {
        Secret(value)
    }

    /// The value itself. Call this only where the secret is actually used.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

pub trait SecretStore: Send + Sync {
    /// URI scheme of this store's references, for example `bitwarden`.
    fn scheme(&self) -> &'static str;
    /// Make the store readable. This is the only call that may prompt, and it
    /// must say which password it asks for and why.
    fn unlock(&mut self, reason: &str) -> Result<()>;
    /// Resolve the part of a reference after `<scheme>://`. Never prompts.
    fn resolve(&self, path: &str) -> Result<Secret>;
    /// Whether the store's tools are installed and set up, for the setup
    /// list. Never prompts and reads no secret.
    fn requirements(&self) -> Vec<Requirement> {
        Vec::new()
    }
}

/// Named secrets kept on this Mac (the login Keychain). Used twice: as the
/// cache of values read from the [`SecretStore`], keyed by their reference
/// (`bitwarden://<item>/password`), and for keys that live only there
/// (`keychain://<name>`), keyed by name.
pub trait Keyring: Send + Sync {
    /// The value, if there is one. May ask macOS to allow access.
    fn get(&self, name: &str) -> Option<Secret>;
    /// Whether there is a value. Reads no value, so it never asks.
    fn has(&self, name: &str) -> bool;
    fn put(&self, name: &str, value: &Secret) -> Result<()>;
    fn forget(&self, name: &str);
    /// Remove every value; returns how many there were.
    fn forget_all(&self) -> Result<usize>;
    /// How many values are cached. Reads no value, so it never asks.
    fn count(&self) -> usize;
}

/// Nothing kept: every session reads from the store, and `keychain://`
/// references cannot be read (not macOS).
pub struct NoKeyring;

impl Keyring for NoKeyring {
    fn get(&self, _: &str) -> Option<Secret> {
        None
    }
    fn has(&self, _: &str) -> bool {
        false
    }
    fn put(&self, _: &str, _: &Secret) -> Result<()> {
        bail!("keys can be kept only in the macOS Keychain")
    }
    fn forget(&self, _: &str) {}
    fn forget_all(&self) -> Result<usize> {
        Ok(0)
    }
    fn count(&self) -> usize {
        0
    }
}

/// The cache of values read from the store: the login Keychain on macOS,
/// none elsewhere.
pub fn key_cache() -> Box<dyn Keyring> {
    keychain::cache()
}

/// The keys that live only in the Keychain (`keychain://<name>`).
pub fn stored_keys() -> Box<dyn Keyring> {
    keychain::stored()
}

/// The scheme of keys that live only in the Keychain.
pub const KEYCHAIN_SCHEME: &str = "keychain";

/// Where new keys go by default, as named in `[secrets] default`.
pub const STORES: [&str; 2] = [KEYCHAIN_SCHEME, "bitwarden"];

/// A `keychain://` name: lower-case letters, digits and hyphens, like a vendor.
pub fn is_key_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
}

/// Resolves the values in the config file. Unlocks the store only if a value
/// actually refers to it and is not cached, so a config without references,
/// or with all of them cached, never prompts.
pub struct Resolver<'a> {
    store: &'a mut dyn SecretStore,
    cache: &'a dyn Keyring,
    stored: &'a dyn Keyring,
    unlocked: bool,
    /// References answered from the cache since the last [`Resolver::take_cached`].
    cached: Vec<String>,
}

impl<'a> Resolver<'a> {
    pub fn new(store: &'a mut dyn SecretStore) -> Self {
        Resolver { store, cache: &NoKeyring, stored: &NoKeyring, unlocked: false, cached: Vec::new() }
    }

    /// `cache`: values read from the store. `stored`: `keychain://` keys.
    pub fn with_keyrings(store: &'a mut dyn SecretStore, cache: &'a dyn Keyring, stored: &'a dyn Keyring) -> Self {
        Resolver { store, cache, stored, unlocked: false, cached: Vec::new() }
    }

    /// Whether resolving `values` needs the store: one of them refers to it
    /// and is not cached. Reads no value.
    pub fn needs_store(store: &dyn SecretStore, cache: &dyn Keyring, values: &[&str]) -> bool {
        let prefix = format!("{}://", store.scheme());
        values.iter().any(|value| value.starts_with(&prefix) && !cache.has(value))
    }

    /// The references answered from the cache since the last call.
    pub fn take_cached(&mut self) -> Vec<String> {
        std::mem::take(&mut self.cached)
    }

    /// Unlock the store now, so a wrong master password fails here and not
    /// as one unreadable secret among others.
    pub fn unlock(&mut self, what: &str) -> Result<()> {
        if !self.unlocked {
            self.store.unlock(&format!("read {what}"))?;
            self.unlocked = true;
        }
        Ok(())
    }

    /// A value that must not be written into the config itself.
    pub fn secret(&mut self, value: &str, what: &str) -> Result<Secret> {
        match self.reference(value, what)? {
            Some(secret) => Ok(secret),
            None => bail!(
                "{what} must be a reference such as {KEYCHAIN_SCHEME}://<name> or {}://<item>/password, not the value itself",
                self.store.scheme()
            ),
        }
    }

    /// A value that may be written into the config or be a reference.
    pub fn plain_or_reference(&mut self, value: &str, what: &str) -> Result<String> {
        Ok(match self.reference(value, what)? {
            Some(secret) => secret.expose().to_string(),
            None => value.to_string(),
        })
    }

    fn reference(&mut self, value: &str, what: &str) -> Result<Option<Secret>> {
        // `env://NAME` reads an environment variable: for tests and for
        // setups without a password manager.
        if let Some(name) = value.strip_prefix("env://") {
            let found = std::env::var(name).map_err(|_| anyhow!("{what}: the environment variable {name} is not set"))?;
            return Ok(Some(Secret::new(found)));
        }
        if let Some(name) = value.strip_prefix(&format!("{KEYCHAIN_SCHEME}://")) {
            return match self.stored.get(name) {
                Some(secret) => Ok(Some(secret)),
                None => bail!(
                    "{what}: no key named \"{name}\" in the macOS Keychain. Paste it in the app's settings, \
                     or run `sandcastle key set {name}`"
                ),
            };
        }
        let prefix = format!("{}://", self.store.scheme());
        let Some(path) = value.strip_prefix(&prefix) else {
            return Ok(None);
        };
        if let Some(secret) = self.cache.get(value) {
            self.cached.push(value.to_string());
            return Ok(Some(secret));
        }
        if !self.unlocked {
            self.store.unlock(&format!("read {what}"))?;
            self.unlocked = true;
        }
        let secret = self.store.resolve(path).map_err(|error| error.context(format!("could not read {what}")))?;
        if self.cache.put(value, &secret).is_err() {
            eprintln!("Note: could not keep a key in the macOS Keychain; the next unlock reads it from the vault again.");
        }
        Ok(Some(secret))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// A cache in memory, for tests.
    #[derive(Default)]
    pub(crate) struct MemoryCache(pub Mutex<BTreeMap<String, String>>);

    impl Keyring for MemoryCache {
        fn get(&self, reference: &str) -> Option<Secret> {
            self.0.lock().unwrap().get(reference).map(|value| Secret::new(value.clone()))
        }
        fn has(&self, reference: &str) -> bool {
            self.0.lock().unwrap().contains_key(reference)
        }
        fn put(&self, reference: &str, value: &Secret) -> Result<()> {
            self.0.lock().unwrap().insert(reference.to_string(), value.expose().to_string());
            Ok(())
        }
        fn forget(&self, reference: &str) {
            self.0.lock().unwrap().remove(reference);
        }
        fn forget_all(&self) -> Result<usize> {
            let mut map = self.0.lock().unwrap();
            let count = map.len();
            map.clear();
            Ok(count)
        }
        fn count(&self) -> usize {
            self.0.lock().unwrap().len()
        }
    }

    struct FakeStore {
        unlocks: u32,
    }

    impl SecretStore for FakeStore {
        fn scheme(&self) -> &'static str {
            "fake"
        }
        fn unlock(&mut self, _reason: &str) -> Result<()> {
            self.unlocks += 1;
            Ok(())
        }
        fn resolve(&self, path: &str) -> Result<Secret> {
            Ok(Secret::new(format!("value-of-{path}")))
        }
    }

    #[test]
    fn cached_values_need_no_unlock_and_new_ones_are_cached() {
        let cache = MemoryCache::default();
        cache.put("fake://a/password", &Secret::new("from-cache".into())).unwrap();
        let mut store = FakeStore { unlocks: 0 };
        assert!(!Resolver::needs_store(&store, &cache, &["fake://a/password", "https://gw", "env://HOME"]));
        assert!(Resolver::needs_store(&store, &cache, &["fake://a/password", "fake://b/password"]));
        let mut resolver = Resolver::with_keyrings(&mut store, &cache, &NoKeyring);
        assert_eq!(resolver.secret("fake://a/password", "a").unwrap().expose(), "from-cache");
        assert_eq!(resolver.take_cached(), ["fake://a/password"]);
        assert_eq!(resolver.secret("fake://b/password", "b").unwrap().expose(), "value-of-b/password");
        assert!(resolver.take_cached().is_empty());
        // `env://` values are never cached.
        resolver.secret("env://HOME", "home").unwrap();
        assert_eq!(store.unlocks, 1);
        assert_eq!(cache.0.lock().unwrap().keys().cloned().collect::<Vec<_>>(), ["fake://a/password", "fake://b/password"]);
    }

    #[test]
    fn references_are_resolved_and_the_store_unlocks_once() {
        let mut store = FakeStore { unlocks: 0 };
        let mut resolver = Resolver::new(&mut store);
        assert_eq!(resolver.secret("fake://item/password", "the key").unwrap().expose(), "value-of-item/password");
        assert_eq!(resolver.plain_or_reference("fake://item/uri", "the URL").unwrap(), "value-of-item/uri");
        assert_eq!(store.unlocks, 1);
    }

    #[test]
    fn plain_values_never_unlock_the_store() {
        let mut store = FakeStore { unlocks: 0 };
        let mut resolver = Resolver::new(&mut store);
        assert_eq!(resolver.plain_or_reference("https://gw.example", "the URL").unwrap(), "https://gw.example");
        assert_eq!(store.unlocks, 0);
    }

    #[test]
    fn a_secret_written_into_the_config_is_rejected() {
        let mut store = FakeStore { unlocks: 0 };
        let error = Resolver::new(&mut store).secret("sk-the-actual-key", "the LLM key").err().unwrap().to_string();
        assert!(error.contains("must be a reference"), "{error}");
        assert!(!error.contains("sk-the-actual-key"), "the value must not be echoed");
    }

    #[test]
    fn keychain_references_read_stored_keys_without_the_store() {
        let stored = MemoryCache::default();
        stored.put("work", &Secret::new("sk-work".into())).unwrap();
        let mut store = FakeStore { unlocks: 0 };
        let mut resolver = Resolver::with_keyrings(&mut store, &NoKeyring, &stored);
        assert_eq!(resolver.secret("keychain://work", "the key").unwrap().expose(), "sk-work");
        let error = resolver.secret("keychain://home", "the key of vendor home").err().unwrap().to_string();
        assert!(error.contains("sandcastle key set home"), "{error}");
        assert!(!Resolver::needs_store(&store, &NoKeyring, &["keychain://work"]));
        assert_eq!(store.unlocks, 0);
    }

    #[test]
    fn env_references_read_the_environment() {
        let mut store = FakeStore { unlocks: 0 };
        let mut resolver = Resolver::new(&mut store);
        assert_eq!(resolver.secret("env://HOME", "x").unwrap().expose(), std::env::var("HOME").unwrap());
        assert!(resolver.secret("env://SANDCASTLE_SURELY_UNSET", "x").is_err());
        assert_eq!(store.unlocks, 0);
    }
}

//! A session: everything that needs a password, obtained once.
//!
//! Opening a session is the secrets phase: the firewall (the root service,
//! or `sudo` for a helper), the secret store's master password unless every
//! key is in the Keychain cache, and every secret the config refers to.
//! Nothing prompts afterwards. Any number of boxes can then start and
//! stop. The CLI opens one session per `up`; the app keeps one while it runs.
//! Dropping the session drops the secrets and removes all firewall rules.

use std::path::Path;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};

use super::config::{self, Config};
use super::lifecycle::App;
use crate::firewall::{self, Firewall, Prompt};
use crate::runtime::BoxState;
use crate::secrets::{self, Keyring, Resolver, Secret, SecretStore};

pub struct Session {
    pub config: Config,
    /// Every vendor's gateway, read at unlock: the URL resolved and the key,
    /// or why it could not be read. A failed vendor does not stop the
    /// session; only boxes that use it cannot start.
    /// Behind a lock so a retry can refill it while boxes run.
    gateways: Mutex<Gateways>,
    /// `None`: no firewall rules (testing without root).
    firewall: Option<Mutex<Firewall>>,
    cache: Box<dyn Keyring>,
    stored: Box<dyn Keyring>,
}

type Gateways = BTreeMap<String, Result<Arc<Gateway>, String>>;

pub struct Gateway {
    pub base_url: String,
    pub key: Secret,
    /// The vendor's store references, to forget in the cache when the
    /// gateway refuses the key.
    references: Vec<String>,
    /// Whether any value came from the cache rather than the store.
    pub from_cache: bool,
}

/// What opening a session is waiting for, for a front end that shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The root service for the firewall: no prompt.
    Service,
    /// `sudo` for the firewall helper: Touch ID or the login password.
    Sudo,
    /// The secret store: unlock it and read every secret.
    Secrets,
}

impl Step {
    pub fn text(self) -> &'static str {
        match self {
            Step::Service => "Connecting to the firewall service.",
            Step::Sudo => "Waiting for Touch ID or your macOS login password (sudo, for the firewall rules).",
            Step::Secrets => "Reading the LLM keys.",
        }
    }
}

/// Whether opening a session will need the store's master password: some
/// value refers to the store and is not in the Keychain cache. For a front
/// end with its own dialog, to know whether to ask for it.
pub fn needs_store_password(cx: &App, store: &dyn SecretStore) -> Result<bool> {
    let config = config::load(cx.home)?;
    Ok(needs_store(&config, store, &*secrets::key_cache()))
}

fn needs_store(config: &Config, store: &dyn SecretStore, cache: &dyn Keyring) -> bool {
    let vendors = config.vendors();
    let values: Vec<&str> = vendors.values().flat_map(|llm| [llm.base_url.as_str(), llm.api_key.as_str()]).collect();
    Resolver::needs_store(store, cache, &values)
}

/// Read every vendor's URL and key, from the cache where it has them. Only
/// unlocking the store is fatal.
fn read_gateways(config: &Config, store: &mut dyn SecretStore, cache: &dyn Keyring, stored: &dyn Keyring) -> Result<Gateways> {
    let vendors = config.vendors();
    let needs_store = needs_store(config, store, cache);
    let prefix = format!("{}://", store.scheme());
    let mut resolver = Resolver::with_keyrings(store, cache, stored);
    if needs_store {
        resolver.unlock("the LLM keys")?;
    }
    Ok(vendors
        .into_iter()
        .map(|(name, llm)| {
            let references: Vec<String> =
                [&llm.base_url, &llm.api_key].into_iter().filter(|value| value.starts_with(&prefix)).cloned().collect();
            let gateway = resolver
                .plain_or_reference(&llm.base_url, &format!("the gateway URL of vendor {name}"))
                .and_then(|base_url| {
                    let key = resolver.secret(&llm.api_key, &format!("the key of vendor {name}"))?;
                    Ok((base_url, key))
                });
            let from_cache = !resolver.take_cached().is_empty();
            let gateway = gateway
                .map(|(base_url, key)| Arc::new(Gateway { base_url, key, references, from_cache }))
                .map_err(|error| format!("{error:#}"));
            (name, gateway)
        })
        .collect())
}

impl Session {
    /// The only code that may prompt. The firewall comes first (the root
    /// service if it is installed, else `sudo`), then the store, which is
    /// unlocked only for values the Keychain cache does not have.
    /// `progress` is told what is being waited for, for a front end that
    /// shows it; the terminal prompts explain themselves.
    /// `cli`: this front end's own `sandcastle` command, to link for Terminal
    /// under the same prompt when it is not there yet (the app; the CLI is
    /// already on the `PATH` when it runs).
    pub fn open(
        cx: &App,
        store: &mut dyn SecretStore,
        sudo: Option<Prompt>,
        cli: Option<&Path>,
        progress: &dyn Fn(Step),
    ) -> Result<Self> {
        let config = config::load(cx.home)?;
        if config.vendors().is_empty() {
            return Err(anyhow!(
                "no LLM gateway configured: add a vendor in the app's settings, or [vendors.<name>] to {}",
                config::path(cx.home).display()
            ));
        }

        let firewall = match sudo {
            Some(prompt) => {
                let mut firewall = match Firewall::connect_service() {
                    // The service adds a missing anchor line and links its own CLI itself.
                    Some(service) => {
                        progress(Step::Service);
                        service?
                    }
                    None => {
                        // A missing line (first run, or removed by a macOS update) is
                        // added by the helper under the same prompt.
                        let add_anchor = !firewall::anchor_configured()?;
                        progress(Step::Sudo);
                        let link_cli = cli.filter(|cli| firewall::cli_link_needed(cli));
                        Firewall::start(prompt, add_anchor, link_cli)?
                    }
                };
                // Boxes an earlier, crashed run left blocked: once a box is
                // gone its rules can go. A box that still runs stays blocked.
                for name in firewall.blocked()? {
                    if cx.runtime.inspect(&name)?.state != BoxState::Running {
                        firewall.unload(&name)?;
                    }
                }
                Some(Mutex::new(firewall))
            }
            None => None,
        };

        progress(Step::Secrets);
        let cache = secrets::key_cache();
        let stored = secrets::stored_keys();
        let gateways = Mutex::new(read_gateways(&config, store, &*cache, &*stored)?);
        Ok(Session { config, gateways, firewall, cache, stored })
    }

    /// Read the vendors from the config file and every key again, for
    /// vendors that failed, were fixed or were added since. Asks for the
    /// store's password again. Running boxes keep what they started with;
    /// the rest of the config (allowlist, limits) stays as it was at unlock.
    pub fn reload_vendors(&self, cx: &App, store: &mut dyn SecretStore) -> Result<()> {
        let config = config::load(cx.home)?;
        let gateways = read_gateways(&config, store, &*self.cache, &*self.stored)?;
        *self.gateways.lock().map_err(|_| anyhow!("the session is in a broken state"))? = gateways;
        Ok(())
    }

    /// The gateway of `vendor` refused its key: forget the vendor's values in
    /// the cache, so the next read (Retry in the app, or the next session)
    /// takes them from the store, and mark the vendor as failed.
    pub fn key_refused(&self, vendor: &str) {
        let mut gateways = self.gateways();
        if let Some(Ok(gateway)) = gateways.get(vendor) {
            for reference in &gateway.references {
                self.cache.forget(reference);
            }
            let reason = if gateway.from_cache {
                "the gateway refused the key kept in the macOS Keychain; it was removed there. \
                 Read the keys again (the vault's master password) to take the current one from the vault"
            } else {
                "the gateway refused the key from the vault; check the key and its reference in the settings"
            };
            gateways.insert(vendor.to_string(), Err(reason.to_string()));
        }
    }

    fn gateways(&self) -> std::sync::MutexGuard<'_, Gateways> {
        // Only plain inserts happen under this lock; a poisoned one still holds a whole map.
        self.gateways.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Vendors whose URL or key could not be read, with the reason.
    pub fn failed_vendors(&self) -> Vec<(String, String)> {
        self.gateways()
            .iter()
            .filter_map(|(name, gateway)| gateway.as_ref().err().map(|error| (name.clone(), error.clone())))
            .collect()
    }

    pub fn vendor_names(&self) -> Vec<String> {
        self.gateways().keys().cloned().collect()
    }

    /// The gateway of `vendor`, or why a box using it cannot start.
    pub fn gateway(&self, vendor: &str) -> Result<Arc<Gateway>> {
        match self.gateways().get(vendor) {
            Some(Ok(gateway)) => Ok(Arc::clone(gateway)),
            Some(Err(error)) => Err(anyhow!("vendor {vendor} could not be read at unlock: {error}")),
            None => Err(anyhow!("there is no vendor named {vendor}; pick another one for this box")),
        }
    }

    pub fn has_firewall(&self) -> bool {
        self.firewall.is_some()
    }

    /// Confine a box. Until this returns, the box must not do anything.
    pub fn firewall_load(&self, box_name: &str, confinement: &firewall::Confinement) -> Result<()> {
        match &self.firewall {
            Some(firewall) => lock(firewall)?.load(box_name, confinement),
            None => Ok(()),
        }
    }

    /// Remove the rules of a box. Call only after the box is gone: a box
    /// that keeps its rules is blocked completely when the session ends.
    pub fn firewall_unload(&self, box_name: &str) -> Result<()> {
        match &self.firewall {
            Some(firewall) => lock(firewall)?.unload(box_name),
            None => Ok(()),
        }
    }
}

fn lock(firewall: &Mutex<Firewall>) -> Result<std::sync::MutexGuard<'_, Firewall>> {
    firewall.lock().map_err(|_| anyhow!("the firewall helper is in a broken state"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::tests::MemoryCache;

    struct Store {
        unlocks: u32,
    }

    impl SecretStore for Store {
        fn scheme(&self) -> &'static str {
            "bitwarden"
        }
        fn unlock(&mut self, _reason: &str) -> Result<()> {
            self.unlocks += 1;
            Ok(())
        }
        fn resolve(&self, path: &str) -> Result<Secret> {
            Ok(Secret::new(format!("vault:{path}")))
        }
    }

    const CONFIG: &str = "[runtime]\nkind = \"apple-container\"\n[vendors.work]\nbase_url = \"bitwarden://gw/uri\"\napi_key = \"bitwarden://gw/password\"\n\
                          [vendors.home]\nbase_url = \"https://home.example\"\napi_key = \"env://HOME\"\n";

    #[test]
    fn the_second_session_reads_the_keys_from_the_cache_without_unlocking() {
        let config = config::parse(CONFIG).unwrap();
        let cache = MemoryCache::default();
        let mut store = Store { unlocks: 0 };
        assert!(needs_store(&config, &store, &cache));
        let first = read_gateways(&config, &mut store, &cache, &crate::secrets::NoKeyring).unwrap();
        assert_eq!(store.unlocks, 1);
        let work = first["work"].as_ref().unwrap();
        assert_eq!((work.base_url.as_str(), work.key.expose(), work.from_cache), ("vault:gw/uri", "vault:gw/password", false));

        assert!(!needs_store(&config, &store, &cache), "everything is cached now");
        let second = read_gateways(&config, &mut store, &cache, &crate::secrets::NoKeyring).unwrap();
        assert_eq!(store.unlocks, 1, "no master password the second time");
        let work = second["work"].as_ref().unwrap();
        assert!(work.from_cache);
        assert_eq!(work.key.expose(), "vault:gw/password");
        assert!(!second["home"].as_ref().unwrap().from_cache, "env:// values are never cached");
    }

    #[test]
    fn a_refused_key_is_forgotten_so_the_next_read_takes_the_vault() {
        let config = config::parse(CONFIG).unwrap();
        let cache = MemoryCache::default();
        let mut store = Store { unlocks: 0 };
        read_gateways(&config, &mut store, &cache, &crate::secrets::NoKeyring).unwrap();
        let session = Session {
            config: config::parse(CONFIG).unwrap(),
            gateways: Mutex::new(read_gateways(&config, &mut store, &cache, &crate::secrets::NoKeyring).unwrap()),
            firewall: None,
            cache: Box::new(MemoryCache(Mutex::new(cache.0.lock().unwrap().clone()))),
            stored: Box::new(crate::secrets::NoKeyring),
        };
        session.key_refused("work");
        assert!(session.gateway("work").err().unwrap().to_string().contains("macOS Keychain"));
        assert!(session.gateway("home").is_ok(), "other vendors are not affected");
        assert!(!session.cache.has("bitwarden://gw/password"));
        assert!(!session.cache.has("bitwarden://gw/uri"));
        assert!(needs_store(&config, &store, &*session.cache));
    }
}

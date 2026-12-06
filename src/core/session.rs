//! A session: everything that needs a password, obtained once.
//!
//! Opening a session is the secrets phase: `sudo` for the firewall helper,
//! the secret store's master password, and every secret the config refers
//! to. Nothing prompts afterwards. Any number of boxes can then start and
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
use crate::secrets::{Resolver, Secret, SecretStore};

pub struct Session {
    pub config: Config,
    /// Every vendor's gateway, read at unlock: the URL resolved and the key,
    /// or why it could not be read. A failed vendor does not stop the
    /// session; only boxes that use it cannot start.
    /// Behind a lock so a retry can refill it while boxes run.
    gateways: Mutex<Gateways>,
    /// `None`: no firewall rules (testing without root).
    firewall: Option<Mutex<Firewall>>,
}

type Gateways = BTreeMap<String, Result<Arc<Gateway>, String>>;

pub struct Gateway {
    pub base_url: String,
    pub key: Secret,
}

/// What opening a session is waiting for, for a front end that shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// `sudo` for the firewall helper: Touch ID or the login password.
    Sudo,
    /// The secret store: unlock it and read every secret.
    Secrets,
}

impl Step {
    pub fn text(self) -> &'static str {
        match self {
            Step::Sudo => "Waiting for Touch ID or your macOS login password (sudo, for the firewall rules).",
            Step::Secrets => "Unlocking the vault and reading the secrets.",
        }
    }
}

/// Whether opening a session will need the store's master password, so a
/// front end with its own dialog knows whether to ask for it.
pub fn needs_store_password(cx: &App, store: &dyn SecretStore) -> Result<bool> {
    let config = config::load(cx.home)?;
    Ok(uses_store(&config, store))
}

fn uses_store(config: &Config, store: &dyn SecretStore) -> bool {
    let prefix = format!("{}://", store.scheme());
    config.vendors().values().any(|llm| llm.base_url.starts_with(&prefix) || llm.api_key.starts_with(&prefix))
}

/// Read every vendor's URL and key. Only unlocking the store is fatal.
fn read_gateways(config: &Config, store: &mut dyn SecretStore) -> Result<Gateways> {
    let vendors = config.vendors();
    let uses_store = uses_store(config, store);
    let mut resolver = Resolver::new(store);
    if uses_store {
        resolver.unlock("the LLM keys")?;
    }
    Ok(vendors
        .into_iter()
        .map(|(name, llm)| {
            let gateway = resolver
                .plain_or_reference(&llm.base_url, &format!("the gateway URL of vendor {name}"))
                .and_then(|base_url| {
                    let key = resolver.secret(&llm.api_key, &format!("the key of vendor {name}"))?;
                    Ok(Arc::new(Gateway { base_url, key }))
                })
                .map_err(|error| format!("{error:#}"));
            (name, gateway)
        })
        .collect())
}

impl Session {
    /// The only code that may prompt. `sudo` comes first, then the store.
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
                // A missing line (first run, or removed by a macOS update) is
                // added by the helper under the same prompt.
                let add_anchor = !firewall::anchor_configured()?;
                progress(Step::Sudo);
                let link_cli = cli.filter(|cli| firewall::cli_link_needed(cli));
                let mut firewall = Firewall::start(prompt, add_anchor, link_cli)?;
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
        let gateways = Mutex::new(read_gateways(&config, store)?);
        Ok(Session { config, gateways, firewall })
    }

    /// Read the vendors from the config file and every key again, for
    /// vendors that failed, were fixed or were added since. Asks for the
    /// store's password again. Running boxes keep what they started with;
    /// the rest of the config (allowlist, limits) stays as it was at unlock.
    pub fn reload_vendors(&self, cx: &App, store: &mut dyn SecretStore) -> Result<()> {
        let config = config::load(cx.home)?;
        let gateways = read_gateways(&config, store)?;
        *self.gateways.lock().map_err(|_| anyhow!("the session is in a broken state"))? = gateways;
        Ok(())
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
    pub fn firewall_load(&self, box_name: &str, interface: &str, rules: &[String]) -> Result<()> {
        match &self.firewall {
            Some(firewall) => lock(firewall)?.load(box_name, interface, rules),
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

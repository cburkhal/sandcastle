//! A session: everything that needs a password, obtained once.
//!
//! Opening a session is the secrets phase: `sudo` for the firewall helper,
//! the secret store's master password, and every secret the config refers
//! to. Nothing prompts afterwards. Any number of boxes can then start and
//! stop. The CLI opens one session per `up`; the app keeps one while it runs.
//! Dropping the session drops the secrets and removes all firewall rules.

use std::sync::Mutex;

use anyhow::{anyhow, Result};

use super::config::{self, Config};
use super::lifecycle::App;
use crate::firewall::{self, Firewall, Prompt};
use crate::runtime::BoxState;
use crate::secrets::{Resolver, Secret, SecretStore};

pub struct Session {
    pub config: Config,
    /// The LLM gateway, with the URL already resolved.
    pub llm_base_url: String,
    pub llm_key: Secret,
    /// `None`: no firewall rules (testing without root).
    firewall: Option<Mutex<Firewall>>,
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
    let prefix = format!("{}://", store.scheme());
    Ok(config.llm.is_some_and(|llm| llm.base_url.starts_with(&prefix) || llm.api_key.starts_with(&prefix)))
}

impl Session {
    /// The only code that may prompt. `sudo` comes first, then the store.
    /// `progress` is told what is being waited for, for a front end that
    /// shows it; the terminal prompts explain themselves.
    pub fn open(cx: &App, store: &mut dyn SecretStore, sudo: Option<Prompt>, progress: &dyn Fn(Step)) -> Result<Self> {
        let config = config::load(cx.home)?;
        let llm = config.llm.as_ref().ok_or_else(|| {
            anyhow!("no LLM gateway configured: add [llm] base_url to {}", config::path(cx.home).display())
        })?;

        let firewall = match sudo {
            Some(prompt) => {
                // A missing line (first run, or removed by a macOS update) is
                // added by the helper under the same prompt.
                let add_anchor = !firewall::anchor_configured()?;
                progress(Step::Sudo);
                let mut firewall = Firewall::start(prompt, add_anchor)?;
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
        let mut resolver = Resolver::new(store);
        let llm_base_url = resolver.plain_or_reference(&llm.base_url, "the LLM gateway URL")?;
        let llm_key = resolver.secret(&llm.api_key, "the LLM key")?;
        Ok(Session { config, llm_base_url, llm_key, firewall })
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

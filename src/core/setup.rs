//! The setup list a front end shows before the first unlock: the modules'
//! own requirements (runtime, secrets store), then the core's (config,
//! firewall line, box image, LLM gateway). Every step is listed, met or not,
//! so the user can work on several at once, for example fill in the gateway
//! while the image builds.

use std::path::Path;

use anyhow::Result;

use super::config::{self, Config};
use super::lifecycle::App;
use crate::firewall;
use crate::secrets::SecretStore;
use crate::setup::{Action, Fix, Requirement};

/// What is known about the box image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageState {
    /// The runtime is not installed.
    NoRuntime,
    /// The runtime is installed but its services are not running (after a
    /// reboot, for example), so the image cannot be looked up.
    Unknown,
    Built,
    Missing,
}

/// The image's state without starting anything.
pub fn image_state(cx: &App) -> ImageState {
    if !cx.runtime.requirements().iter().all(|requirement| requirement.met) {
        return ImageState::NoRuntime;
    }
    match cx.runtime.image_digest(&cx.default_agent().image().tag) {
        Ok(Some(_)) => ImageState::Built,
        Ok(None) => ImageState::Missing,
        Err(_) => ImageState::Unknown,
    }
}

/// `with_firewall` is false when started with `--no-firewall`.
pub fn requirements(cx: &App, store: &dyn SecretStore, with_firewall: bool) -> Vec<Requirement> {
    let mut list = cx.runtime.requirements();
    let image = image_state(cx);
    let anchor = with_firewall.then(|| firewall::anchor_configured().unwrap_or(false));
    let config = config::load(cx.home);
    // The store's tools only when something uses it: keys in the macOS
    // Keychain need nothing installed. A broken config shows its own step.
    if config.as_ref().is_ok_and(|config| config.uses_store(store.scheme())) {
        list.extend(store.requirements());
    }
    list.extend(own(&config, &config::path(cx.home), anchor, image));
    list
}

/// The core's steps, from what was found. `anchor` is `None` without the
/// firewall.
fn own(config: &Result<Config>, config_path: &Path, anchor: Option<bool>, image: ImageState) -> Vec<Requirement> {
    let mut list = Vec::new();
    list.push(match config {
        Ok(_) => Requirement::met("config", "Config file", config_path.display().to_string()),
        Err(error) => Requirement::missing("config", "Config file", format!("{error:#}"), vec![Fix::EditConfig]),
    });

    const FIREWALL: &str = "Firewall line in /etc/pf.conf";
    match anchor {
        None => {}
        Some(true) => list.push(Requirement::met("firewall", FIREWALL, "In place.")),
        // Not a blocker: unlocking adds it under the admin prompt it asks
        // for anyway (`Firewall::start`).
        Some(false) => list.push(Requirement::met(
            "firewall",
            FIREWALL,
            format!(
                "Not yet; added when you unlock, under the same Touch ID or password. One line in {} gives \
                 sandcastle a place for the firewall rules of each box; it allows or blocks nothing by itself.",
                firewall::PF_CONF
            ),
        )),
    }

    const IMAGE: &str = "Box image";
    list.push(match image {
        ImageState::Built => Requirement::met("image", IMAGE, "Built."),
        ImageState::Unknown => Requirement::met("image", IMAGE, "Checked once Apple container runs."),
        ImageState::NoRuntime => Requirement::missing("image", IMAGE, "Built once Apple container is installed.", Vec::new()),
        ImageState::Missing => Requirement::missing(
            "image",
            IMAGE,
            "The Linux image every box runs. Building it takes a few minutes and needs no password.",
            vec![Fix::Run(Action::BuildImage)],
        ),
    });

    const LLM: &str = "LLM gateway";
    list.push(match config {
        Ok(config) if !config.vendors().is_empty() => {
            let names: Vec<String> = config.vendors().into_keys().collect();
            Requirement::met("llm", LLM, format!("Vendors: {}", names.join(", ")))
        }
        // Optional (owner answer 72): Claude Code boxes use the owner's
        // subscription and need no gateway.
        Ok(_) => Requirement::met(
            "llm",
            LLM,
            "Optional. OpenCode boxes need a vendor: a gateway the agent's model requests go to (an OpenAI-compatible URL), \
             and its key. Add one under Settings (the gear button). Without one, only Claude (subscription) boxes can start.",
        ),
        Err(_) => Requirement::missing("llm", LLM, "Fix the config file first.", Vec::new()),
    });
    list
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn run(config: &str, anchor: Option<bool>, image: ImageState) -> Vec<Requirement> {
        own(&config::parse(config), &PathBuf::from("/home/u/.config/sandcastle/config.toml"), anchor, image)
    }

    fn step<'a>(list: &'a [Requirement], id: &str) -> &'a Requirement {
        list.iter().find(|requirement| requirement.id == id).unwrap_or_else(|| panic!("no step {id}"))
    }

    const WITH_LLM: &str = "[agent]\nkind = \"opencode\"\n[runtime]\nkind = \"apple-container\"\n\
                            [llm]\nbase_url = \"https://gw.example\"\napi_key = \"bitwarden://item/password\"\n";

    #[test]
    fn a_complete_setup_meets_every_step() {
        let list = run(WITH_LLM, Some(true), ImageState::Built);
        assert!(list.iter().all(|r| r.met && r.fixes.is_empty()), "{list:?}");
    }

    #[test]
    fn the_fresh_default_config_offers_the_app_actions() {
        let list = run(config::DEFAULT_CONFIG, Some(false), ImageState::Missing);
        assert!(step(&list, "config").met, "the default config parses");
        assert!(step(&list, "firewall").met, "unlocking adds the line");
        assert!(step(&list, "firewall").detail.contains("added when you unlock"));
        assert_eq!(step(&list, "image").fixes, [Fix::Run(Action::BuildImage)]);
        assert!(step(&list, "llm").met, "a vendor is optional: Claude boxes need none");
        assert!(step(&list, "llm").detail.starts_with("Optional"));
    }

    #[test]
    fn an_image_that_cannot_be_checked_does_not_block() {
        assert!(step(&run(WITH_LLM, Some(true), ImageState::Unknown), "image").met);
        let without_runtime = run(WITH_LLM, Some(true), ImageState::NoRuntime);
        assert!(!step(&without_runtime, "image").met);
        assert!(step(&without_runtime, "image").fixes.is_empty(), "nothing to build with yet");
    }

    #[test]
    fn without_the_firewall_there_is_no_firewall_step() {
        let list = run(WITH_LLM, None, ImageState::Built);
        assert!(list.iter().all(|r| r.id != "firewall"));
        assert!(list.iter().all(|r| r.met));
    }

    #[test]
    fn a_broken_config_points_at_the_file_and_holds_back_the_gateway_step() {
        let list = run("[agent]\nkind = \"opencode\"\n", Some(true), ImageState::Built);
        assert_eq!(step(&list, "config").fixes, [Fix::EditConfig]);
        assert!(!step(&list, "llm").met);
        assert!(step(&list, "llm").fixes.is_empty());
    }
}

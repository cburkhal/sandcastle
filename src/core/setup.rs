//! The setup list a front end shows before the first unlock: the modules'
//! own requirements (runtime, secrets store), then the core's (config,
//! `init`, LLM gateway). Every step is listed, met or not, so the user can
//! work on several at once, for example edit the config while the image
//! builds.

use std::path::Path;

use anyhow::Result;

use super::config::{self, Config};
use super::lifecycle::App;
use crate::firewall;
use crate::secrets::SecretStore;
use crate::setup::{Fix, Requirement};

/// `init_command` is how the user can run `sandcastle init` on this Mac,
/// ready to paste; a front end knows where its CLI is. `with_firewall` is
/// false when started with `--no-firewall`.
pub fn requirements(cx: &App, store: &dyn SecretStore, with_firewall: bool, init_command: &str) -> Vec<Requirement> {
    let mut list = cx.runtime.requirements();
    let runtime_ok = list.iter().all(|requirement| requirement.met);
    let tag = cx.agent.image().tag;
    // `None`: cannot tell now (the runtime is missing or not started).
    let image = if runtime_ok { cx.runtime.image_digest(&tag).ok().map(|digest| digest.is_some()) } else { None };
    let anchor = with_firewall.then(|| firewall::anchor_configured().unwrap_or(false));
    list.extend(store.requirements());
    list.extend(own(&config::load(cx.home), &config::path(cx.home), anchor, image, &tag, init_command));
    list
}

/// The core's steps, from what was found. `anchor` is `None` without the
/// firewall, `image` is `None` when it cannot be checked.
fn own(
    config: &Result<Config>,
    config_path: &Path,
    anchor: Option<bool>,
    image: Option<bool>,
    tag: &str,
    init_command: &str,
) -> Vec<Requirement> {
    let config_step = match config {
        Ok(_) => Requirement::met("Config file", config_path.display().to_string()),
        Err(error) => Requirement::missing("Config file", format!("{error:#}"), vec![Fix::EditConfig]),
    };

    const INIT: &str = "Firewall line and box image";
    let mut missing = Vec::new();
    if anchor == Some(false) {
        missing.push(format!("the sandcastle line in {} (a macOS update may remove it)", firewall::PF_CONF));
    }
    if image == Some(false) {
        missing.push(format!("the box image {tag}"));
    }
    let init_step = if missing.is_empty() {
        let mut detail = match anchor {
            Some(_) => format!("The sandcastle line in {} is in place.", firewall::PF_CONF),
            None => "No firewall (started with --no-firewall).".to_string(),
        };
        detail.push_str(match image {
            Some(_) => " The box image is built.",
            None => " The box image is checked once Apple container runs.",
        });
        Requirement::met(INIT, detail)
    } else {
        Requirement::missing(
            INIT,
            format!(
                "Missing: {}. Run this once in Terminal. It asks for your macOS password to add one line to {} \
                 and builds the image, which takes a few minutes.",
                missing.join("; "),
                firewall::PF_CONF
            ),
            vec![Fix::Command(format!("{init_command} init"))],
        )
    };

    const LLM: &str = "LLM gateway configured";
    let llm_step = match config {
        Ok(Config { llm: Some(llm), .. }) => Requirement::met(LLM, format!("Gateway: {}", llm.base_url)),
        Ok(_) => Requirement::missing(
            LLM,
            "Add an [llm] section to the config file: base_url, the gateway's address, and api_key, a reference \
             such as bitwarden://<item name>/password. Never the key itself. The file has an example to uncomment.",
            vec![Fix::EditConfig],
        ),
        Err(_) => Requirement::missing(LLM, "Fix the config file first.", Vec::new()),
    };

    vec![config_step, init_step, llm_step]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn run(config: &str, anchor: Option<bool>, image: Option<bool>) -> Vec<Requirement> {
        own(&config::parse(config), &PathBuf::from("/home/u/.config/sandcastle/config.toml"), anchor, image, "img:1", "/App/sandcastle")
    }

    const WITH_LLM: &str = "[agent]\nkind = \"opencode\"\n[runtime]\nkind = \"apple-container\"\n\
                            [llm]\nbase_url = \"https://gw.example\"\napi_key = \"bitwarden://item/password\"\n";

    #[test]
    fn a_complete_setup_meets_every_step() {
        let list = run(WITH_LLM, Some(true), Some(true));
        assert!(list.iter().all(|r| r.met), "{list:?}");
        assert!(list.iter().all(|r| r.fixes.is_empty()));
    }

    #[test]
    fn the_fresh_default_config_lacks_only_the_gateway_and_init() {
        let list = run(config::DEFAULT_CONFIG, Some(false), Some(false));
        assert!(list[0].met, "the default config parses");
        assert!(!list[1].met);
        assert!(list[1].detail.contains("/etc/pf.conf") && list[1].detail.contains("img:1"), "{}", list[1].detail);
        assert_eq!(list[1].fixes, [Fix::Command("/App/sandcastle init".into())]);
        assert!(!list[2].met);
        assert_eq!(list[2].fixes, [Fix::EditConfig]);
    }

    #[test]
    fn an_image_that_cannot_be_checked_does_not_block() {
        let list = run(WITH_LLM, Some(true), None);
        assert!(list[1].met);
        assert!(list[1].detail.contains("once Apple container runs"));
    }

    #[test]
    fn without_the_firewall_the_pf_line_is_not_needed() {
        let list = run(WITH_LLM, None, Some(false));
        assert!(!list[1].met);
        assert!(!list[1].detail.contains("pf.conf line"));
        assert!(!list[1].detail.contains("sandcastle line"), "{}", list[1].detail);
        assert!(run(WITH_LLM, None, Some(true))[1].met);
    }

    #[test]
    fn a_broken_config_points_at_the_file_and_holds_back_the_gateway_step() {
        let list = run("[agent]\nkind = \"opencode\"\n", Some(true), Some(true));
        assert!(!list[0].met);
        assert_eq!(list[0].fixes, [Fix::EditConfig]);
        assert!(!list[2].met);
        assert!(list[2].fixes.is_empty());
    }
}

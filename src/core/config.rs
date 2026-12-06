//! `~/.config/sandcastle/config.toml`: secret *references* only, never values.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// Written by `sandcastle init` when no config exists yet.
pub const DEFAULT_CONFIG: &str = r#"# sandcastle configuration. Secret references only, never secret values.

[agent]
kind = "opencode"

[runtime]
kind = "apple-container"

# Where secret references below are looked up.
[secrets]
kind = "bitwarden"

# The OpenAI-compatible gateway the agent's model requests go to. Fill this in.
# api_key must be a reference, never the key itself:
#   bitwarden://<item name or id>/password   read from Bitwarden at `sandcastle up`
#   env://NAME                               read from an environment variable
# base_url may be written out or be a reference too, for example
#   bitwarden://<item>/uri   (the item's website field)
# [llm]
# base_url = "https://<litellm-host>"
# api_key  = "bitwarden://<item>/password"

# Hosts the box may open HTTPS connections to, through the relay. Exact names.
[egress]
allow = ["registry.npmjs.org", "github.com", "codeload.github.com"]

# Limits for each box.
[limits]
cpus = 4
memory = "4G"
"#;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub agent: Kind,
    pub runtime: Kind,
    #[serde(default = "default_secrets")]
    pub secrets: Kind,
    pub llm: Option<Llm>,
    #[serde(default)]
    pub egress: Egress,
    #[serde(default)]
    pub limits: Limits,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Llm {
    pub base_url: String,
    pub api_key: String,
}

fn default_secrets() -> Kind {
    Kind { kind: "bitwarden".into() }
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Egress {
    pub allow: Vec<String>,
}

impl Default for Egress {
    fn default() -> Self {
        Egress { allow: ["registry.npmjs.org", "github.com", "codeload.github.com"].map(String::from).to_vec() }
    }
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Kind {
    pub kind: String,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub cpus: u32,
    pub memory: String,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { cpus: 4, memory: "4G".into() }
    }
}

pub fn path(home: &Path) -> PathBuf {
    home.join(".config/sandcastle/config.toml")
}

pub fn parse(text: &str) -> Result<Config> {
    let config: Config = toml::from_str(text)?;
    // One implementation per module exists so far; name anything else clearly.
    if config.agent.kind != "opencode" {
        bail!("unknown agent kind \"{}\" (supported: \"opencode\")", config.agent.kind);
    }
    if config.runtime.kind != "apple-container" {
        bail!("unknown runtime kind \"{}\" (supported: \"apple-container\")", config.runtime.kind);
    }
    if config.secrets.kind != "bitwarden" {
        bail!("unknown secrets kind \"{}\" (supported: \"bitwarden\")", config.secrets.kind);
    }
    Ok(config)
}

pub fn load(home: &Path) -> Result<Config> {
    let path = path(home);
    let text = fs::read_to_string(&path)
        .with_context(|| format!("no config at {}; run `sandcastle init` first", path.display()))?;
    parse(&text).with_context(|| format!("invalid config {}", path.display()))
}

/// What the app's settings view edits. Everything else in the file stays
/// as it is, comments included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// Both empty: no gateway configured.
    pub llm_base_url: String,
    pub llm_api_key: String,
    pub egress_allow: Vec<String>,
    pub cpus: u32,
    pub memory: String,
}

/// A gateway URL without a trailing `/v1`: vendors document their URL
/// with it, and the relay adds `/v1/...` itself.
pub fn without_v1(url: &str) -> &str {
    let url = url.trim_end_matches('/');
    url.strip_suffix("/v1").unwrap_or(url).trim_end_matches('/')
}

impl Settings {
    pub fn of(config: &Config) -> Self {
        Settings {
            llm_base_url: config.llm.as_ref().map(|llm| llm.base_url.clone()).unwrap_or_default(),
            llm_api_key: config.llm.as_ref().map(|llm| llm.api_key.clone()).unwrap_or_default(),
            egress_allow: config.egress.allow.clone(),
            cpus: config.limits.cpus,
            memory: config.limits.memory.clone(),
        }
    }

    /// Trimmed, host names in lower case, duplicates and empty lines gone.
    fn normalized(&self) -> Self {
        let mut allow: Vec<String> = Vec::new();
        for host in &self.egress_allow {
            let host = host.trim().to_ascii_lowercase();
            if !host.is_empty() && !allow.contains(&host) {
                allow.push(host);
            }
        }
        Settings {
            llm_base_url: without_v1(self.llm_base_url.trim()).to_string(),
            llm_api_key: self.llm_api_key.trim().to_string(),
            egress_allow: allow,
            cpus: self.cpus,
            memory: self.memory.trim().to_string(),
        }
    }

    /// Every problem at once, so the form can show them together. Values
    /// of the key field are never repeated: the user may have pasted the key.
    fn problems(&self, secrets_kind: &str) -> Vec<String> {
        let mut problems = Vec::new();
        let reference = |value: &str| value.starts_with(&format!("{secrets_kind}://")) || value.starts_with("env://");
        match (self.llm_base_url.is_empty(), self.llm_api_key.is_empty()) {
            (true, true) => {}
            (false, true) => problems.push("The gateway needs a key reference.".to_string()),
            (true, false) => problems.push("The key reference needs a gateway URL.".to_string()),
            (false, false) => {
                let url = &self.llm_base_url;
                let local = ["http://127.0.0.1", "http://localhost"]
                    .iter()
                    .any(|prefix| url.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '/'])));
                if !(url.starts_with("https://") || local || reference(url)) {
                    problems.push(format!(
                        "The gateway URL must start with https:// (http:// only for 127.0.0.1), or be a reference such as {secrets_kind}://<item>/uri."
                    ));
                }
                if !reference(&self.llm_api_key) {
                    problems.push(format!(
                        "The key must be a reference such as {secrets_kind}://<item name>/password, never the key itself."
                    ));
                }
            }
        }
        for host in &self.egress_allow {
            if !is_host_name(host) {
                problems.push(format!("\"{host}\" is not an exact host name such as registry.npmjs.org (no scheme, port, path or wildcard)."));
            }
        }
        if self.cpus == 0 {
            problems.push("A box needs at least 1 CPU.".to_string());
        }
        let digits = self.memory.trim_end_matches(['M', 'G']);
        if self.memory.len() != digits.len() + 1 || digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) || digits.starts_with('0') {
            problems.push("Memory is a number with M or G, for example 4G.".to_string());
        }
        problems
    }
}

/// A DNS name with at least two labels: letters, digits and inner hyphens.
fn is_host_name(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    labels.len() >= 2
        && host.len() <= 253
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

/// Write `settings` into the config file. Only values that changed are
/// written; comments and everything else stay. The result must parse, or
/// nothing is written.
pub fn save_settings(home: &Path, settings: &Settings) -> Result<()> {
    let path = path(home);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => DEFAULT_CONFIG.to_string(),
        Err(error) => return Err(error).with_context(|| format!("could not read {}", path.display())),
    };
    let current = parse(&text).with_context(|| format!("fix {} first", path.display()))?;
    let settings = settings.normalized();
    let problems = settings.problems(&current.secrets.kind);
    if !problems.is_empty() {
        bail!("{}", problems.join("\n"));
    }
    let new = edit_settings(&text, &Settings::of(&current), &settings)?;
    parse(&new).context("the edited config does not parse")?;
    fs::create_dir_all(path.parent().expect("config path has a parent"))?;
    // Written next to it and renamed: a crash never leaves half a file.
    let temporary = path.with_extension("toml.saving");
    fs::write(&temporary, new)?;
    fs::rename(&temporary, &path)?;
    Ok(())
}

fn edit_settings(text: &str, old: &Settings, new: &Settings) -> Result<String> {
    use toml_edit::{value, Array, DocumentMut, Item, Table};
    let mut doc: DocumentMut = text.parse().context("the config is not valid TOML")?;
    let table = |doc: &mut DocumentMut, name: &str| {
        if !doc.contains_table(name) {
            doc.insert(name, Item::Table(Table::new()));
        }
    };
    if new.llm_base_url.is_empty() {
        doc.remove("llm");
    } else if (&new.llm_base_url, &new.llm_api_key) != (&old.llm_base_url, &old.llm_api_key) {
        table(&mut doc, "llm");
        doc["llm"]["base_url"] = value(new.llm_base_url.as_str());
        doc["llm"]["api_key"] = value(new.llm_api_key.as_str());
    }
    if new.egress_allow != old.egress_allow {
        table(&mut doc, "egress");
        doc["egress"]["allow"] = value(new.egress_allow.iter().map(String::as_str).collect::<Array>());
    }
    if (new.cpus, &new.memory) != (old.cpus, &old.memory) {
        table(&mut doc, "limits");
        doc["limits"]["cpus"] = value(i64::from(new.cpus));
        doc["limits"]["memory"] = value(new.memory.as_str());
    }
    Ok(doc.to_string())
}

/// Write the default config unless one exists. Returns `true` if it was written.
pub fn write_default(home: &Path) -> Result<bool> {
    let path = path(home);
    if path.exists() {
        return Ok(false);
    }
    fs::create_dir_all(path.parent().expect("config path has a parent"))?;
    fs::write(&path, DEFAULT_CONFIG)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trailing_v1_is_dropped_from_the_gateway_url() {
        assert_eq!(without_v1("https://router.requesty.ai/v1"), "https://router.requesty.ai");
        assert_eq!(without_v1("https://router.requesty.ai/v1/"), "https://router.requesty.ai");
        assert_eq!(without_v1("https://gw.example/api"), "https://gw.example/api");
        assert_eq!(without_v1("https://gw.example/v10"), "https://gw.example/v10");
        let saved = Settings { llm_base_url: " https://router.requesty.ai/v1 ".into(), ..Settings::of(&parse(DEFAULT_CONFIG).unwrap()) }.normalized();
        assert_eq!(saved.llm_base_url, "https://router.requesty.ai");
    }

    #[test]
    fn default_config_parses() {
        let config = parse(DEFAULT_CONFIG).unwrap();
        assert_eq!(config.agent.kind, "opencode");
        assert_eq!(config.limits, Limits::default());
        assert_eq!(config.egress, Egress::default());
        assert_eq!(config.llm, None, "the gateway URL is for the user to fill in");
    }

    #[test]
    fn llm_and_egress_are_read() {
        let config = parse(
            "[agent]\nkind = \"opencode\"\n[runtime]\nkind = \"apple-container\"\n\
             [llm]\nbase_url = \"https://gw.example/api\"\napi_key = \"bitwarden://item/password\"\n[egress]\nallow = [\"example.org\"]\n",
        )
        .unwrap();
        let llm = config.llm.unwrap();
        assert_eq!(llm.base_url, "https://gw.example/api");
        assert_eq!(llm.api_key, "bitwarden://item/password");
        assert_eq!(config.secrets.kind, "bitwarden");
        assert_eq!(config.egress.allow, ["example.org"]);
    }

    #[test]
    fn limits_are_optional() {
        let config = parse("[agent]\nkind = \"opencode\"\n[runtime]\nkind = \"apple-container\"\n").unwrap();
        assert_eq!(config.limits.cpus, 4);
    }

    fn settings(url: &str, key: &str) -> Settings {
        Settings { llm_base_url: url.into(), llm_api_key: key.into(), ..Settings::of(&parse(DEFAULT_CONFIG).unwrap()) }
    }

    #[test]
    fn saving_settings_keeps_comments_and_unchanged_lines() {
        let home = std::env::temp_dir().join(format!("sandcastle-settings-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        write_default(&home).unwrap();
        let mut new = settings("https://gw.example", "bitwarden://gateway/password");
        new.egress_allow.push(" Example.ORG ".into());
        save_settings(&home, &new).unwrap();
        let text = fs::read_to_string(path(&home)).unwrap();
        assert!(text.contains("# sandcastle configuration. Secret references only"), "{text}");
        assert!(text.contains("# Limits for each box."), "{text}");
        assert!(text.contains("memory = \"4G\""), "unchanged lines keep their form: {text}");
        let config = load(&home).unwrap();
        assert_eq!(config.llm.as_ref().unwrap().api_key, "bitwarden://gateway/password");
        assert_eq!(config.egress.allow.last().unwrap(), "example.org");

        // Clearing the gateway removes the section again.
        save_settings(&home, &settings("", "")).unwrap();
        assert_eq!(load(&home).unwrap().llm, None);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn settings_are_checked_before_anything_is_written() {
        let ok = |s: &Settings| s.normalized().problems("bitwarden").is_empty();
        assert!(ok(&settings("", "")));
        assert!(ok(&settings("https://gw.example/api", "bitwarden://item/password")));
        assert!(ok(&settings("bitwarden://item/uri", "env://KEY")));
        assert!(ok(&settings("http://127.0.0.1:4000", "env://KEY")));
        assert!(!ok(&settings("http://gw.example", "env://KEY")));
        assert!(!ok(&settings("http://127.0.0.1.evil.example", "env://KEY")));
        assert!(!ok(&settings("https://gw.example", "")));

        let pasted = settings("https://gw.example", "sk-the-actual-key").problems("bitwarden").join(" ");
        assert!(pasted.contains("never the key itself"), "{pasted}");
        assert!(!pasted.contains("sk-the-actual-key"), "the key is never repeated");

        for host in ["*.example.org", "https://example.org", "example.org:443", "localhost", "exa_mple.org", "-a.org"] {
            let mut s = settings("", "");
            s.egress_allow = vec![host.into()];
            assert!(!ok(&s), "{host} must be refused");
        }
        let mut s = settings("", "");
        s.cpus = 0;
        s.memory = "4 GB".into();
        assert_eq!(s.problems("bitwarden").len(), 2);
    }

    #[test]
    fn unknown_kinds_and_keys_are_rejected() {
        assert!(parse("[agent]\nkind = \"other\"\n[runtime]\nkind = \"apple-container\"\n").is_err());
        assert!(parse("[agent]\nkind = \"opencode\"\n[runtime]\nkind = \"docker\"\n").is_err());
        assert!(parse("[agent]\nkind = \"opencode\"\ntypo = 1\n[runtime]\nkind = \"apple-container\"\n").is_err());
    }
}

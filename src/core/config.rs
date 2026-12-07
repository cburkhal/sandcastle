//! `~/.config/sandcastle/config.toml`: secret *references* only, never values.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// Written by `sandcastle init` when no config exists yet.
pub const DEFAULT_CONFIG: &str = r#"# sandcastle configuration. Secret references only, never secret values.

[runtime]
kind = "apple-container"

# Where secret references below are looked up.
[secrets]
kind = "bitwarden"

# The OpenAI-compatible gateways ("vendors") the agent's model requests go to.
# Each box uses one of them. Add at least one, here or in the app's settings.
# api_key must be a reference, never the key itself:
#   bitwarden://<item name or id>/password   read from Bitwarden at unlock
#   env://NAME                               read from an environment variable
# base_url may be written out or be a reference too, for example
#   bitwarden://<item>/uri   (the item's website field)
# [vendors.work]
# base_url = "https://<litellm-host>"
# api_key  = "bitwarden://<item>/password"

# Hosts the box may open HTTPS connections to, through the relay. Exact names;
# "host:8443" for a port other than 443.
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
    /// From before the agent was chosen per box; accepted and ignored.
    #[serde(default)]
    pub agent: Option<Kind>,
    pub runtime: Kind,
    #[serde(default = "default_secrets")]
    pub secrets: Kind,
    /// The single gateway of configs from before vendors; read as the vendor
    /// "default". Saving the settings moves it to `[vendors.default]`.
    pub llm: Option<Llm>,
    #[serde(default)]
    pub vendors: BTreeMap<String, Llm>,
    #[serde(default)]
    pub egress: Egress,
    #[serde(default)]
    pub limits: Limits,
}

/// The name configs from before vendors give their single gateway.
pub const DEFAULT_VENDOR: &str = "default";

#[derive(Debug, Clone, Deserialize, PartialEq)]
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
    /// Hosts on the owner's own network (LAN, Tailscale) a box may reach.
    /// Only these may resolve to private addresses; see the egress proxy.
    #[serde(default)]
    pub private: Vec<String>,
}

impl Default for Egress {
    fn default() -> Self {
        Egress {
            allow: ["registry.npmjs.org", "github.com", "codeload.github.com"].map(String::from).to_vec(),
            private: Vec::new(),
        }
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
    if config.runtime.kind != "apple-container" {
        bail!("unknown runtime kind \"{}\" (supported: \"apple-container\")", config.runtime.kind);
    }
    if config.secrets.kind != "bitwarden" {
        bail!("unknown secrets kind \"{}\" (supported: \"bitwarden\")", config.secrets.kind);
    }
    if config.llm.is_some() && !config.vendors.is_empty() {
        bail!("[llm] and [vendors] together: move [llm] to [vendors.{DEFAULT_VENDOR}]");
    }
    if let Some(name) = config.vendors.keys().find(|name| !is_vendor_name(name)) {
        bail!("vendor name \"{name}\": use lower-case letters, digits and hyphens, up to 32");
    }
    if let Some(entry) = config.egress.allow.iter().find(|entry| allow_entry(entry).is_none()) {
        bail!("[egress] allow: \"{entry}\" {NOT_AN_ENTRY}");
    }
    if let Some(entry) = config.egress.private.iter().find(|entry| allow_entry(entry).is_none()) {
        bail!("[egress] private: \"{entry}\" {NOT_AN_ENTRY}");
    }
    Ok(config)
}

impl Config {
    /// Every gateway by name; the old `[llm]` counts as "default".
    pub fn vendors(&self) -> BTreeMap<String, Llm> {
        match &self.llm {
            Some(llm) => BTreeMap::from([(DEFAULT_VENDOR.to_string(), llm.clone())]),
            None => self.vendors.clone(),
        }
    }
}

pub fn is_vendor_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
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
    /// In name order. Empty: no gateway configured.
    pub vendors: Vec<VendorSettings>,
    pub egress_allow: Vec<String>,
    /// Hosts on the owner's network (`[egress] private`).
    #[serde(default)]
    pub egress_private: Vec<String>,
    pub cpus: u32,
    pub memory: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VendorSettings {
    pub name: String,
    pub base_url: String,
    pub api_key: String,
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
            vendors: config
                .vendors()
                .into_iter()
                .map(|(name, llm)| VendorSettings { name, base_url: llm.base_url, api_key: llm.api_key })
                .collect(),
            egress_allow: config.egress.allow.clone(),
            egress_private: config.egress.private.clone(),
            cpus: config.limits.cpus,
            memory: config.limits.memory.clone(),
        }
    }

    /// Trimmed, host names in lower case, duplicates and empty lines gone.
    fn normalized(&self) -> Self {
        fn entries(hosts: &[String]) -> Vec<String> {
            let mut clean: Vec<String> = Vec::new();
            for host in hosts {
                let host = host.trim().to_ascii_lowercase();
                // Kept as typed when invalid, so `problems` can name it.
                let host = canonical_entry(&host).unwrap_or(host);
                if !host.is_empty() && !clean.contains(&host) {
                    clean.push(host);
                }
            }
            clean
        }
        let mut vendors: Vec<VendorSettings> = self
            .vendors
            .iter()
            .map(|vendor| VendorSettings {
                name: vendor.name.trim().to_ascii_lowercase(),
                base_url: without_v1(vendor.base_url.trim()).to_string(),
                api_key: vendor.api_key.trim().to_string(),
            })
            .collect();
        vendors.sort_by(|a, b| a.name.cmp(&b.name));
        Settings {
            vendors,
            egress_allow: entries(&self.egress_allow),
            egress_private: entries(&self.egress_private),
            cpus: self.cpus,
            memory: self.memory.trim().to_string(),
        }
    }

    /// Every problem at once, so the form can show them together. Values
    /// of the key field are never repeated: the user may have pasted the key.
    fn problems(&self, secrets_kind: &str) -> Vec<String> {
        let mut problems = Vec::new();
        let reference = |value: &str| value.starts_with(&format!("{secrets_kind}://")) || value.starts_with("env://");
        for (index, vendor) in self.vendors.iter().enumerate() {
            let name = &vendor.name;
            if !is_vendor_name(name) {
                problems.push(format!(
                    "Vendor name \"{name}\": use lower-case letters, digits and hyphens, up to 32, for example work or requesty."
                ));
            } else if self.vendors[..index].iter().any(|other| &other.name == name) {
                problems.push(format!("The vendor name \"{name}\" is used twice."));
            }
            let url = &vendor.base_url;
            let local = ["http://127.0.0.1", "http://localhost"]
                .iter()
                .any(|prefix| url.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '/'])));
            if !(url.starts_with("https://") || local || reference(url)) {
                problems.push(format!(
                    "Vendor \"{name}\": the gateway URL must start with https:// (http:// only for 127.0.0.1), or be a reference such as {secrets_kind}://<item>/uri."
                ));
            }
            if !reference(&vendor.api_key) {
                problems.push(format!(
                    "Vendor \"{name}\": the key must be a reference such as {secrets_kind}://<item name>/password, never the key itself."
                ));
            }
        }
        for host in self.egress_allow.iter().chain(&self.egress_private) {
            if allow_entry(host).is_none() {
                problems.push(format!("\"{host}\" {NOT_AN_ENTRY}"));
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

/// Trim, lowercase and dedupe a list of allowlist entries; refuse anything
/// that is not an exact host name with an optional port.
pub fn clean_hosts<S: AsRef<str>>(hosts: &[S]) -> Result<Vec<String>> {
    let mut clean: Vec<String> = Vec::new();
    for host in hosts.iter().map(|host| host.as_ref().trim().to_ascii_lowercase()).filter(|host| !host.is_empty()) {
        let Some(host) = canonical_entry(&host) else {
            bail!("\"{host}\" {NOT_AN_ENTRY}");
        };
        if !clean.contains(&host) {
            clean.push(host);
        }
    }
    Ok(clean)
}

const NOT_AN_ENTRY: &str =
    "is not an exact host name such as pypi.org, or one with a port such as example.org:8443 (no scheme, path or wildcard).";

/// The port of an allowlist entry without one.
pub const HTTPS_PORT: u16 = 443;

/// An allowlist entry: an exact host name, optionally with a port
/// (`example.org:8443`). Without one the port is 443. The box reaches every
/// entry through a CONNECT tunnel, so the traffic is whatever the box sends
/// (normally TLS); the proxy only controls where it goes.
pub fn allow_entry(entry: &str) -> Option<(&str, u16)> {
    let (host, port) = match entry.rsplit_once(':') {
        Some((host, port)) => {
            if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (host, port.parse::<u16>().ok().filter(|port| *port != 0)?)
        }
        None => (entry, HTTPS_PORT),
    };
    is_host_name(host).then_some((host, port))
}

/// The one way to write an entry: `host` for port 443, `host:port` otherwise.
fn canonical_entry(entry: &str) -> Option<String> {
    let (host, port) = allow_entry(entry)?;
    Some(if port == HTTPS_PORT { host.to_string() } else { format!("{host}:{port}") })
}

/// A DNS name with at least two labels: letters, digits and inner hyphens.
pub fn is_host_name(host: &str) -> bool {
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
    if new.vendors != old.vendors {
        // Written whole; an old `[llm]` becomes a vendor on the way.
        doc.remove("llm");
        doc.remove("vendors");
        if !new.vendors.is_empty() {
            let mut vendors = Table::new();
            vendors.set_implicit(true);
            for vendor in &new.vendors {
                let mut entry = Table::new();
                entry["base_url"] = value(vendor.base_url.as_str());
                entry["api_key"] = value(vendor.api_key.as_str());
                vendors.insert(&vendor.name, Item::Table(entry));
            }
            doc.insert("vendors", Item::Table(vendors));
        }
    }
    if new.egress_allow != old.egress_allow {
        table(&mut doc, "egress");
        doc["egress"]["allow"] = value(new.egress_allow.iter().map(String::as_str).collect::<Array>());
    }
    if new.egress_private != old.egress_private {
        table(&mut doc, "egress");
        if new.egress_private.is_empty() {
            if let Some(egress) = doc["egress"].as_table_mut() {
                egress.remove("private");
            }
        } else {
            doc["egress"]["private"] = value(new.egress_private.iter().map(String::as_str).collect::<Array>());
        }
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
        let saved = settings(" https://router.requesty.ai/v1 ", "env://KEY").normalized();
        assert_eq!(saved.vendors[0].base_url, "https://router.requesty.ai");
    }

    #[test]
    fn default_config_parses() {
        let config = parse(DEFAULT_CONFIG).unwrap();
        assert_eq!(config.agent, None, "the agent is chosen per box");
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

    /// One vendor "work", or none when both are empty.
    fn settings(url: &str, key: &str) -> Settings {
        let vendors = if url.is_empty() && key.is_empty() {
            Vec::new()
        } else {
            vec![VendorSettings { name: "work".into(), base_url: url.into(), api_key: key.into() }]
        };
        Settings { vendors, ..Settings::of(&parse(DEFAULT_CONFIG).unwrap()) }
    }

    const BASE: &str = "[agent]\nkind = \"opencode\"\n[runtime]\nkind = \"apple-container\"\n";

    #[test]
    fn an_old_llm_section_is_the_vendor_default_until_saved() {
        let old = format!("{BASE}[llm]\nbase_url = \"https://gw.example\"\napi_key = \"env://KEY\"\n");
        let config = parse(&old).unwrap();
        assert_eq!(config.vendors().keys().collect::<Vec<_>>(), ["default"]);

        let mut new = Settings::of(&config);
        new.vendors.push(VendorSettings { name: "requesty".into(), base_url: "https://router.requesty.ai/v1".into(), api_key: "bitwarden://r/password".into() });
        let text = edit_settings(&old, &Settings::of(&config), &new.normalized()).unwrap();
        let saved = parse(&text).unwrap();
        assert!(saved.llm.is_none(), "{text}");
        assert_eq!(saved.vendors().keys().collect::<Vec<_>>(), ["default", "requesty"]);
        assert_eq!(saved.vendors()["requesty"].base_url, "https://router.requesty.ai");
    }

    #[test]
    fn llm_and_vendors_together_or_bad_names_are_refused() {
        assert!(parse(&format!("{BASE}[llm]\nbase_url = \"https://a\"\napi_key = \"env://K\"\n[vendors.b]\nbase_url = \"https://b\"\napi_key = \"env://K\"\n")).is_err());
        assert!(parse(&format!("{BASE}[vendors.Work]\nbase_url = \"https://b\"\napi_key = \"env://K\"\n")).is_err());
        let mut twice = settings("https://a.example", "env://K");
        twice.vendors.push(twice.vendors[0].clone());
        assert!(twice.normalized().problems("bitwarden").join(" ").contains("used twice"));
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
        assert_eq!(config.vendors()["work"].api_key, "bitwarden://gateway/password");
        assert_eq!(config.egress.allow.last().unwrap(), "example.org");
        assert!(config.egress.private.is_empty(), "no private list unless one is given");

        let mut private = Settings::of(&config);
        private.egress_private = vec!["Pi.Example.TS.net:8443".into()];
        save_settings(&home, &private).unwrap();
        assert_eq!(load(&home).unwrap().egress.private, ["pi.example.ts.net:8443"]);
        private.egress_private.clear();
        save_settings(&home, &private).unwrap();
        assert!(!fs::read_to_string(path(&home)).unwrap().contains("private"), "an empty list leaves no line");

        // Clearing the gateway removes the section again.
        save_settings(&home, &settings("", "")).unwrap();
        assert!(load(&home).unwrap().vendors().is_empty());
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

        for host in ["*.example.org", "https://example.org", "example.org:", "example.org:0", "example.org:65536",
            "example.org:+80", "example.org:8443/x", "localhost", "localhost:8443", "exa_mple.org", "-a.org"] {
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
    fn allowlist_entries_may_name_a_port() {
        assert_eq!(allow_entry("example.org"), Some(("example.org", 443)));
        assert_eq!(allow_entry("example.org:8843"), Some(("example.org", 8843)));
        assert_eq!(allow_entry("example.org:65535"), Some(("example.org", 65535)));
        assert_eq!(
            clean_hosts(&["Example.ORG:443", "example.org", "example.org:08843", "example.org:8843"]).unwrap(),
            ["example.org", "example.org:8843"]
        );
        assert!(clean_hosts(&["example.org:http"]).is_err());
        let base = "[runtime]\nkind = \"apple-container\"\n[egress]\nallow = ";
        assert!(parse(&format!("{base}[\"example.org:8843\"]\n")).is_ok());
        assert!(parse(&format!("{base}[]\nprivate = [\"pi.example.ts.net:8443\"]\n")).is_ok());
        assert!(parse(&format!("{base}[\"https://example.org\"]\n")).is_err());
    }

    #[test]
    fn unknown_kinds_and_keys_are_rejected() {
        // The agent is chosen per box now; an old [agent] section is ignored.
        assert!(parse("[agent]\nkind = \"other\"\n[runtime]\nkind = \"apple-container\"\n").is_ok());
        assert!(parse("[agent]\nkind = \"opencode\"\n[runtime]\nkind = \"docker\"\n").is_err());
        assert!(parse("[agent]\nkind = \"opencode\"\ntypo = 1\n[runtime]\nkind = \"apple-container\"\n").is_err());
    }
}

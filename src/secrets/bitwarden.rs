//! Secrets from Bitwarden through its CLI, `bw`.
//!
//! This is the only file that may invoke `bw`. References look like
//! `bitwarden://<item name or id>/<field>` with field `password`, `username`,
//! `uri` (the website field) or `notes`.
//!
//! Login and unlock are separate in Bitwarden: login downloads the encrypted
//! vault and lasts until `bw logout`; unlock decrypts it with the master
//! password and yields a session key, which is kept in this process only.

use std::io::Read;
use std::process::{Command, Stdio};

use anyhow::{anyhow, bail, Context, Result};

use super::{Secret, SecretStore};
use crate::setup::{self, Action, Fix, Requirement};

const BIN: &str = "bw";
/// Keychain entries for a Bitwarden personal API key (see README.md).
const KEYCHAIN_CLIENT_ID: &str = "bitwarden-client-id";
const KEYCHAIN_CLIENT_SECRET: &str = "bitwarden-client-secret";

pub struct Bitwarden {
    session: Option<Secret>,
    /// Master password collected by a front end without a terminal.
    password: Option<Secret>,
}

/// Name of the variable that carries the master password to `bw unlock`.
const PASSWORD_ENV: &str = "SANDCASTLE_BW_PASSWORD";

impl Bitwarden {
    /// `bw` asks for the master password on the terminal.
    pub fn new() -> Self {
        Bitwarden { session: None, password: None }
    }

    /// For front ends without a terminal: the master password was typed into
    /// their own dialog. It is passed to `bw unlock` once, by environment
    /// variable, and dropped.
    pub fn with_password(password: Secret) -> Self {
        Bitwarden { session: None, password: Some(password) }
    }

    fn status(&self) -> Result<String> {
        let output = Command::new(BIN)
            .arg("status")
            .stderr(Stdio::null())
            .output()
            .with_context(|| format!("could not start `{BIN}`; is the Bitwarden CLI installed?"))?;
        parse_status(&String::from_utf8_lossy(&output.stdout))
    }

    /// Log in with the API key from the Keychain if there is one, otherwise
    /// interactively.
    fn login(&self) -> Result<()> {
        let id = keychain(KEYCHAIN_CLIENT_ID);
        let secret = keychain(KEYCHAIN_CLIENT_SECRET);
        let status = if let (Some(id), Some(secret)) = (id, secret) {
            println!("Bitwarden: logging in with the API key from the macOS Keychain.");
            Command::new(BIN)
                .args(["login", "--apikey"])
                .env("BW_CLIENTID", id.expose())
                .env("BW_CLIENTSECRET", secret.expose())
                .stdout(Stdio::null())
                .status()?
        } else if self.password.is_some() {
            bail!("the Bitwarden CLI is not logged in on this Mac. Run `bw login` in a terminal once (see README.md)");
        } else {
            println!("\n>> Bitwarden login (email, MASTER password, and a second factor if you use one)");
            println!("   Needed once: this Mac's Bitwarden CLI is not logged in.");
            Command::new(BIN).arg("login").stdout(Stdio::null()).status()?
        };
        if !status.success() {
            bail!("Bitwarden login failed");
        }
        Ok(())
    }
}

/// Whether the user's Keychain has a generic password for `service`. Reads
/// only its attributes, so macOS never asks to allow access.
fn keychain_has(service: &str) -> bool {
    let Ok(user) = std::env::var("USER") else { return false };
    Command::new("security")
        .args(["find-generic-password", "-a", &user, "-s", service])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Read a generic password from the user's Keychain, if present.
fn keychain(service: &str) -> Option<Secret> {
    let user = std::env::var("USER").ok()?;
    let output = Command::new("security")
        .args(["find-generic-password", "-a", &user, "-s", service, "-w"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let value = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (output.status.success() && !value.is_empty()).then(|| Secret::new(value))
}

/// The vault servers a front end can offer by name. Anything else is a
/// self-hosted server's own URL.
pub const SERVER_US: &str = "https://vault.bitwarden.com";
pub const SERVER_EU: &str = "https://vault.bitwarden.eu";

/// How a front end without a terminal logs the CLI in: email and master
/// password, with a two-step code once the server asks for one. `method` is
/// Bitwarden's number: 0 authenticator app, 1 email, 3 YubiKey.
pub struct Login {
    pub email: String,
    pub password: Secret,
    pub two_step: Option<(u8, String)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoginOutcome {
    LoggedIn,
    /// The server wants a code: a two-step code, or a new-device code sent
    /// by email. The CLI takes only the first one without a terminal.
    CodeRequired,
}

impl Bitwarden {
    /// Refresh the local copy of the vault. `bw` downloads it at login and
    /// never again on its own, so items added later were "Not found."
    /// Offline, the old copy is still usable: a failure is reported, not fatal.
    fn sync(&self) {
        let Some(session) = &self.session else { return };
        let synced = Command::new(BIN)
            .arg("sync")
            .env("BW_SESSION", session.expose())
            .env("BW_NOINTERACTION", "true")
            .stdin(Stdio::null())
            .output();
        if !matches!(synced, Ok(ref output) if output.status.success()) {
            eprintln!("Note: could not sync the Bitwarden vault; using the copy from the last sync.");
        }
    }

    /// The vault server the CLI talks to; `bw status` reports none for the
    /// default (bitwarden.com).
    pub fn server(&self) -> Result<String> {
        let output = Command::new(BIN).arg("status").stdin(Stdio::null()).stderr(Stdio::null()).output()?;
        let value: serde_json::Value =
            serde_json::from_slice(&output.stdout).context("unexpected `bw status` output")?;
        Ok(value["serverUrl"].as_str().filter(|url| !url.is_empty()).unwrap_or(SERVER_US).to_string())
    }

    /// Log the CLI in without a terminal: point it at `server`, then log in.
    /// Only possible while logged out, which is when a front end offers it.
    pub fn log_in(&self, server: &str, login: Login) -> Result<LoginOutcome> {
        if !server.starts_with("https://") {
            bail!("the Bitwarden server URL must start with https://");
        }
        // `bw config server` reports nothing useful on success; it fails
        // while logged in.
        let configured = Command::new(BIN)
            .args(["config", "server", server])
            .env("BW_NOINTERACTION", "true")
            .stdin(Stdio::null())
            .output()?;
        if !configured.status.success() {
            bail!("could not set the Bitwarden server: {}", String::from_utf8_lossy(&configured.stderr).trim());
        }
        let mut command = Command::new(BIN);
        // Fails with a message instead of waiting for a prompt nobody sees.
        command.env("BW_NOINTERACTION", "true").stdin(Stdio::null());
        let Login { email, password, two_step } = &login;
        if email.trim().is_empty() || email.contains(char::is_whitespace) {
            bail!("enter the email address of your Bitwarden account");
        }
        // The password by environment, not by argument: arguments show up in `ps`.
        command.args(["login", email.trim(), "--passwordenv", PASSWORD_ENV]).env(PASSWORD_ENV, password.expose());
        if let Some((method, code)) = two_step {
            command.args(["--method", &method.to_string(), "--code", code.trim()]);
        }
        let output = command.output()?;
        if output.status.success() {
            return Ok(LoginOutcome::LoggedIn);
        }
        login_failure(&String::from_utf8_lossy(&output.stdout), &String::from_utf8_lossy(&output.stderr))
    }
}

/// What a failed `bw login` said. Its messages hold no secrets.
fn login_failure(stdout: &str, stderr: &str) -> Result<LoginOutcome> {
    let said = format!("{} {}", stdout.trim(), stderr.trim());
    if said.contains("Code is required.") {
        return Ok(LoginOutcome::CodeRequired);
    }
    let said = said.trim();
    bail!("Bitwarden login failed: {}", if said.is_empty() { "no reason given" } else { said })
}

fn parse_status(json: &str) -> Result<String> {
    let value: serde_json::Value = serde_json::from_str(json).context("unexpected `bw status` output")?;
    value["status"].as_str().map(str::to_string).ok_or_else(|| anyhow!("`bw status` reports no status"))
}

/// Split `<item>/<field>` and check the field.
fn parse_path(path: &str) -> Result<(&str, &str)> {
    let (item, field) = path
        .rsplit_once('/')
        .ok_or_else(|| anyhow!("a Bitwarden reference looks like bitwarden://<item>/password"))?;
    if item.is_empty() {
        bail!("the Bitwarden reference names no item");
    }
    if !["password", "username", "uri", "notes"].contains(&field) {
        bail!("unknown Bitwarden field \"{field}\" (supported: password, username, uri, notes)");
    }
    Ok((item, field))
}

impl SecretStore for Bitwarden {
    fn scheme(&self) -> &'static str {
        "bitwarden"
    }

    fn unlock(&mut self, reason: &str) -> Result<()> {
        if self.status()? == "unauthenticated" {
            self.login()?;
        }
        let mut command = Command::new(BIN);
        command.args(["unlock", "--raw"]).stdout(Stdio::piped());
        // Taken, not borrowed: the password is needed exactly once.
        let password = self.password.take();
        if let Some(password) = &password {
            // By environment, not by argument: arguments show up in `ps`.
            command.args(["--passwordenv", PASSWORD_ENV]).env(PASSWORD_ENV, password.expose());
            command.stdin(Stdio::null()).stderr(Stdio::null());
        } else {
            // The prompt itself comes from `bw` and only says "Master password".
            println!("\n>> Bitwarden MASTER password (unlocks your vault for this run only)");
            println!("   Needed to: {reason}");
            command.stdin(Stdio::inherit()).stderr(Stdio::inherit());
        }
        let mut child = command.spawn()?;
        let mut session = String::new();
        child.stdout.take().expect("stdout was piped").read_to_string(&mut session)?;
        if !child.wait()?.success() || session.trim().is_empty() {
            bail!("Bitwarden unlock failed (wrong master password?)");
        }
        // `bw` leaves the cursor on the prompt line.
        println!();
        self.session = Some(Secret::new(session.trim().to_string()));
        self.sync();
        Ok(())
    }

    fn requirements(&self) -> Vec<Requirement> {
        const INSTALLED: &str = "Bitwarden CLI installed";
        const LOGGED_IN: &str = "Bitwarden CLI logged in";
        // One call answers both: `bw status` fails to start without the CLI.
        let Ok(output) = Command::new(BIN).arg("status").stdin(Stdio::null()).stderr(Stdio::null()).output() else {
            let (detail, fix) = if setup::on_path("brew") {
                ("sandcastle reads the LLM key from Bitwarden through its command-line tool, `bw`.", Fix::Command("brew install bitwarden-cli".into()))
            } else {
                (
                    "sandcastle reads the LLM key from Bitwarden through its command-line tool, `bw`. \
                     Homebrew is not installed: install it from brew.sh and run `brew install bitwarden-cli`, \
                     or download `bw` from Bitwarden's page.",
                    Fix::Link("https://bitwarden.com/help/cli/".into()),
                )
            };
            return vec![
                Requirement::missing("secrets-installed", INSTALLED, detail, vec![fix]),
                Requirement::missing("secrets-login", LOGGED_IN, "Possible once the Bitwarden CLI is installed.", Vec::new()),
            ];
        };
        let installed = Requirement::met("secrets-installed", INSTALLED, "Found `bw`.");
        let logged_in = match parse_status(&String::from_utf8_lossy(&output.stdout)) {
            Ok(status) if status == "unauthenticated" => {
                if keychain_has(KEYCHAIN_CLIENT_ID) && keychain_has(KEYCHAIN_CLIENT_SECRET) {
                    Requirement::met("secrets-login", LOGGED_IN, "Not yet; sandcastle logs in with the API key from the macOS Keychain when you unlock.")
                } else {
                    Requirement::missing(
                        "secrets-login",
                        LOGGED_IN,
                        "Needed once on this Mac: the Bitwarden CLI downloads your vault, still encrypted. \
                         Your vault stays locked until you unlock sandcastle.",
                        vec![Fix::Run(Action::SecretsLogin)],
                    )
                }
            }
            Ok(status) => Requirement::met("secrets-login", LOGGED_IN, format!("Logged in; the vault is {status}.")),
            Err(error) => Requirement::missing("secrets-login", LOGGED_IN, format!("{error:#}"), vec![Fix::Command("bw status".into())]),
        };
        vec![installed, logged_in]
    }

    fn resolve(&self, path: &str) -> Result<Secret> {
        let (item, field) = parse_path(path)?;
        let session = self.session.as_ref().ok_or_else(|| anyhow!("the Bitwarden vault is locked"))?;
        let output = Command::new(BIN)
            .args(["get", field, item])
            // By environment, not by argument: arguments show up in `ps`.
            .env("BW_SESSION", session.expose())
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            // `bw` answers "Not found." or "More than one result was found."; no secret in there.
            bail!("Bitwarden item \"{item}\": {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        let value = String::from_utf8(output.stdout).context("the Bitwarden value is not text")?.trim().to_string();
        if value.is_empty() {
            bail!("Bitwarden item \"{item}\" has an empty {field}");
        }
        Ok(Secret::new(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_is_read_from_json() {
        assert_eq!(parse_status(r#"{"serverUrl":null,"status":"locked"}"#).unwrap(), "locked");
        assert!(parse_status("not json").is_err());
        assert!(parse_status("{}").is_err());
    }

    #[test]
    fn references_split_into_item_and_field() {
        assert_eq!(parse_path("vshn-llm-router/password").unwrap(), ("vshn-llm-router", "password"));
        assert_eq!(parse_path("folder/item name/uri").unwrap(), ("folder/item name", "uri"));
        assert!(parse_path("item").is_err());
        assert!(parse_path("/password").is_err());
        assert!(parse_path("item/totp").is_err());
    }

    #[test]
    fn a_missing_code_is_told_apart_from_other_failures() {
        assert_eq!(login_failure("", "Code is required.").unwrap(), LoginOutcome::CodeRequired);
        let error = login_failure("Username or password is incorrect. Try again.", "").unwrap_err().to_string();
        assert!(error.contains("Username or password is incorrect"), "{error}");
        assert!(login_failure("", "").unwrap_err().to_string().contains("no reason given"));
    }

    #[test]
    fn a_locked_store_resolves_nothing() {
        assert!(Bitwarden::new().resolve("item/password").is_err());
    }
}

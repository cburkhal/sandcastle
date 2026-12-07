//! The sandcastle app: a window on top of the same library the CLI uses.
//!
//! The app is one session (see `sandcastle::core::session`): when the user
//! unlocks it, it asks for the Bitwarden master password unless every key is
//! in the Keychain cache, and for `sudo` unless the firewall service is on,
//! and then starts and stops boxes without asking again. Locking or quitting
//! stops every box, drops the secrets and removes the firewall rules.
//!
//! The chat itself stays in the browser. The window never loads remote
//! content, and its only powers are the commands below.

mod service;

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sandcastle::agent::Agent;
use sandcastle::core::lifecycle::{self, App};
use sandcastle::core::session::{self, Session, Step};
use sandcastle::core::up::{self, RunningBox};
use sandcastle::core::state::{MergeMode, PushMode};
use sandcastle::core::{config, git, push, state};
use sandcastle::firewall::Prompt;
use sandcastle::runtime::apple_container::AppleContainer;
use sandcastle::runtime::BoxState;
use sandcastle::secrets::bitwarden::{Bitwarden, Login, LoginOutcome};
use sandcastle::secrets::Secret;
use sandcastle::core::config::Settings;
use sandcastle::setup::{self, Action, Fix, Requirement};
use serde::Serialize;
use tokio::sync::Mutex;

static RUNTIME: AppleContainer = AppleContainer;
/// The agents a box can run, the default first.
static AGENTS: std::sync::LazyLock<[&'static dyn Agent; 2]> = std::sync::LazyLock::new(sandcastle::agent::all);

/// What the password dialog says when unlocking: what root is needed for.
/// Unlocking also adds the line to /etc/pf.conf when it is missing (first
/// run, or after a macOS update removed it) and links the `sandcastle`
/// command for Terminal when it is not there yet.
fn askpass_unlock(add_anchor: bool, link_cli: bool) -> String {
    let mut tasks = Vec::new();
    if add_anchor {
        tasks.push("add one line to /etc/pf.conf");
    }
    if link_cli {
        tasks.push("link the sandcastle command to /usr/local/bin");
    }
    tasks.push("load firewall rules");
    let last = tasks.pop().unwrap_or_default();
    let tasks = if tasks.is_empty() { last.to_string() } else { format!("{} and {last}", tasks.join(", ")) };
    format!(
        "sandcastle needs your macOS login password (sudo) to {tasks}. \
         A box may reach only the sandcastle relay on this Mac, and only this Mac may reach the box."
    )
}

/// Write the program `sudo -A` runs when Touch ID is not set up for sudo or
/// was cancelled. `message` is one of the fixed texts above: no quotes.
fn write_askpass(home: &Path, name: &str, message: &str) -> anyhow::Result<PathBuf> {
    let script = format!(
        "#!/bin/sh\nexec /usr/bin/osascript \\\n  -e 'display dialog \"{message}\" default answer \"\" with hidden answer with title \"sandcastle\" with icon caution' \\\n  -e 'text returned of result'\n"
    );
    let path = state::dir(home).join(name);
    std::fs::create_dir_all(state::dir(home))?;
    std::fs::write(&path, script)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
    Ok(path)
}

/// The app makes sure the box image exists without a click (owner decision,
/// 2026-12-05): no root, no secret, only time and a download.
#[derive(Debug, Clone, PartialEq)]
enum ImageJob {
    NotStarted,
    Running,
    Finished,
    Failed(String),
}

struct Inner {
    home: PathBuf,
    /// From the `--no-firewall` flag: no pf rules, for testing without root.
    firewall: bool,
    session: Mutex<Option<Arc<Session>>>,
    boxes: Mutex<HashMap<String, RunningBox>>,
    /// What a running command is waiting for, shown in the window.
    progress: std::sync::Mutex<Progress>,
    /// Things that happened without a click, shown once.
    notices: std::sync::Mutex<Vec<String>>,
    /// Refused pushes (box, branch) the owner was already told about.
    told_refused: std::sync::Mutex<HashSet<(String, String)>>,
    /// The last setup check and when it ran: `bw status` alone takes about
    /// a second, too slow for every refresh of the window.
    requirements: std::sync::Mutex<Option<(Instant, Vec<Requirement>)>>,
    image_job: std::sync::Mutex<ImageJob>,
    /// Running boxes whose agent was seen logged in; not checked again.
    logged_in: std::sync::Mutex<HashSet<String>>,
    /// Boxes being started, by name, with the stage the start is in. Starts
    /// run side by side; the window shows each box's stage.
    starting: std::sync::Mutex<HashMap<String, String>>,
}

/// How long a setup check is reused. The window refreshes every 5 seconds.
const REQUIREMENTS_TTL: Duration = Duration::from_secs(10);

impl Inner {
    fn cx(&self) -> App<'_> {
        App { home: &self.home, runtime: &RUNTIME, agents: &*AGENTS }
    }

    /// How many login steps are done in the running box `name`. A box seen
    /// logged in is not checked again until it starts anew.
    fn login_done(&self, cx: &App, name: &str, all: usize) -> usize {
        if self.logged_in.lock().map(|seen| seen.contains(name)).unwrap_or(false) {
            return all;
        }
        let done = match up::login_progress(cx, name) {
            Ok(Some((done, _))) => done,
            _ => 0,
        };
        if done >= all {
            if let Ok(mut seen) = self.logged_in.lock() {
                seen.insert(name.to_string());
            }
        }
        done
    }

    fn set_progress(&self, step: u8, text: &str) {
        if let Ok(mut progress) = self.progress.lock() {
            *progress = Progress { step, text: text.to_string() };
        }
    }

    fn set_starting(&self, name: &str, stage: Option<&str>) {
        if let Ok(mut starting) = self.starting.lock() {
            match stage {
                Some(stage) => starting.insert(name.to_string(), stage.to_string()),
                None => starting.remove(name),
            };
        }
    }

    fn notice(&self, notice: String) {
        if let Ok(mut notices) = self.notices.lock() {
            notices.push(notice);
        }
    }

    /// What must be in place before a session can open, each with what to
    /// do. Blocking (it runs `bw` and `container`); reused for a few seconds
    /// unless `fresh`. Starts the image job the first time the runtime is
    /// there.
    fn requirements(self: &Arc<Self>, fresh: bool) -> Vec<Requirement> {
        let cached = if fresh { None } else { self.cached_requirements() };
        let list = cached.unwrap_or_else(|| {
            // The default config holds no secret and only restrictive
            // defaults, so it is written without asking. A failure shows up
            // in the list.
            let _ = config::write_default(&self.home);
            let list = sandcastle::core::setup::requirements(&self.cx(), &Bitwarden::new(), self.firewall);
            if let Ok(mut cached) = self.requirements.lock() {
                *cached = Some((Instant::now(), list.clone()));
            }
            list
        });
        let runtime = list.iter().any(|requirement| requirement.id == "runtime" && requirement.met);
        if runtime && self.image_job() == ImageJob::NotStarted {
            self.start_image_job();
        }
        self.with_image_job(list)
    }

    fn cached_requirements(&self) -> Option<Vec<Requirement>> {
        let cached = self.requirements.lock().ok()?;
        let (at, list) = cached.as_ref()?;
        (at.elapsed() < REQUIREMENTS_TTL).then(|| list.clone())
    }

    /// The next check runs instead of reusing the last one.
    fn forget_requirements(&self) {
        if let Ok(mut cached) = self.requirements.lock() {
            *cached = None;
        }
    }

    /// Whether `fix` is one the setup list offers right now. The window can
    /// copy and open only those.
    fn offers(&self, fix: &Fix) -> bool {
        self.requirements
            .lock()
            .map(|cached| cached.as_ref().is_some_and(|(_, list)| list.iter().any(|r| r.fixes.contains(fix))))
            .unwrap_or(false)
    }

    /// The checksum of an installer the setup list offers at `url`.
    fn offered_installer(&self, url: &str) -> Option<String> {
        let cached = self.requirements.lock().ok()?;
        let (_, list) = cached.as_ref()?;
        list.iter().flat_map(|r| &r.fixes).find_map(|fix| match fix {
            Fix::Installer { url: offered, sha256 } if offered == url => Some(sha256.clone()),
            _ => None,
        })
    }

    fn image_job(&self) -> ImageJob {
        self.image_job.lock().map(|job| job.clone()).unwrap_or(ImageJob::NotStarted)
    }

    /// Start Apple container and build the image if it is missing, in the
    /// background. Does nothing while a build runs.
    fn start_image_job(self: &Arc<Self>) {
        {
            let Ok(mut job) = self.image_job.lock() else { return };
            if *job == ImageJob::Running {
                return;
            }
            *job = ImageJob::Running;
        }
        let inner = Arc::clone(self);
        std::thread::spawn(move || {
            let cx = inner.cx();
            let result = cx.runtime.ensure_started().and_then(|()| {
                if sandcastle::core::setup::image_state(&cx) == sandcastle::core::setup::ImageState::Built {
                    return Ok(());
                }
                lifecycle::build_image(&cx, cx.default_agent()).map(|_| ())
            });
            if let Ok(mut job) = inner.image_job.lock() {
                *job = match result {
                    Ok(()) => ImageJob::Finished,
                    Err(error) => ImageJob::Failed(format!("{error:#}")),
                };
            }
            inner.forget_requirements();
        });
    }

    /// The image step as the running or failed job sees it.
    fn with_image_job(&self, mut list: Vec<Requirement>) -> Vec<Requirement> {
        let job = self.image_job();
        if let Some(step) = list.iter_mut().find(|requirement| requirement.id == "image") {
            match job {
                // Only while the image is not known to be there: the job
                // also runs at every start, just to start Apple container,
                // and must not bring up the setup list for a built image.
                ImageJob::Running if !step.met => {
                    step.met = false;
                    step.detail = "Starting Apple container and building the image if needed. The first build \
                        downloads a few hundred MB and takes a few minutes; do the other steps meanwhile."
                        .into();
                    step.fixes = Vec::new();
                }
                ImageJob::Failed(error) => {
                    step.met = false;
                    step.detail = format!(
                        "The build failed: {error}. To see the full output, run in Terminal: {} init",
                        cli_command()
                    );
                    step.fixes = vec![Fix::Run(Action::BuildImage)];
                }
                ImageJob::Running | ImageJob::NotStarted | ImageJob::Finished => {}
            }
        }
        list
    }
}

/// What a running command is waiting for. `step` numbers the unlock steps
/// the window lists (0: none of them).
#[derive(Clone, Default, Serialize)]
struct Progress {
    step: u8,
    text: String,
}

const UNLOCK_RUNTIME: u8 = 1;
const UNLOCK_SUDO: u8 = 2;
const UNLOCK_SECRETS: u8 = 3;

type Shared<'a> = tauri::State<'a, Arc<Inner>>;

/// Errors cross to the window as text. Core errors never contain secrets.
fn text(error: anyhow::Error) -> String {
    format!("{error:#}")
}

#[derive(Serialize)]
struct BoxView {
    name: String,
    repo: String,
    running: bool,
    /// "off", "ask", "always" or "all": what `git push` in the box leads to.
    push_mode: &'static str,
    /// "off", "checks" or "always": what follows a publish.
    merge: &'static str,
    /// Hosts the box was refused or could not reach lately: (host, why).
    refused: Vec<(String, String)>,
    /// Branches the agent asked to publish and the owner has not decided on.
    requests: Vec<push::Request>,
    /// The vendor the box uses; `None` for a box from before vendors.
    vendor: Option<String>,
    /// Hosts on top of the config's allowlist, for this box only.
    extra_hosts: Vec<String>,
    /// Hosts on the owner's network, for this box only.
    private_hosts: Vec<String>,
    /// Running, and its hosts changed since it started (here or in
    /// Settings): they apply only after a restart.
    hosts_pending: bool,
    /// The agent's kind and its name for people.
    agent: String,
    agent_title: String,
    /// Whether the box has its own vendor; Claude Code boxes do not.
    uses_vendor: bool,
    /// Where the owner talks to an agent without a chat page on this Mac.
    remote_url: Option<String>,
    /// Running, and its agent waits for its own login.
    needs_login: bool,
    /// The agent's login steps, and how many are done, while it waits.
    login_steps: Vec<LoginStepView>,
    login_done: usize,
    /// The agent has a terminal UI (`sandcastle claude`).
    has_terminal: bool,
}

#[derive(Serialize)]
struct LoginStepView {
    title: &'static str,
    hint: &'static str,
}

#[derive(Serialize)]
struct VendorFailure {
    name: String,
    error: String,
}

#[derive(Serialize)]
struct Status {
    version: &'static str,
    unlocked: bool,
    firewall: bool,
    needs_password: bool,
    boxes: Vec<BoxView>,
    /// While locked: what must be in place before unlocking can work.
    requirements: Vec<Requirement>,
    /// Things that happened without a click since the last call.
    notices: Vec<String>,
    /// The configured vendors, for choosing one per box.
    vendors: Vec<String>,
    /// While unlocked: vendors whose key could not be read at unlock.
    vendor_failures: Vec<VendorFailure>,
    /// The firewall service: on, waiting for approval, off, or not in this build.
    service: service::State,
    /// How many vault keys the macOS Keychain holds a copy of.
    saved_keys: usize,
    /// Boxes being started, by name, with the stage each start is in. A new
    /// box may not have a record yet.
    starting: HashMap<String, String>,
}

#[tauri::command]
async fn status(inner: Shared<'_>) -> Result<Status, String> {
    // Before taking any lock: the check can take a second.
    let requirements = if inner.session.lock().await.is_some() {
        Vec::new()
    } else {
        let worker = Arc::clone(&inner);
        tauri::async_runtime::spawn_blocking(move || worker.requirements(false)).await.map_err(|error| error.to_string())?
    };
    let cx = inner.cx();
    // Lock order everywhere: session first, then boxes.
    let session = inner.session.lock().await;
    let mut boxes = inner.boxes.lock().await;
    let unlocked = session.is_some();
    // With a broken config the unlock form is not shown at all.
    let needs_password = session::needs_store_password(&cx, &Bitwarden::new()).unwrap_or(true);

    // A box that stopped by itself still has a relay and firewall rules.
    if let Some(session) = session.as_ref() {
        let mut gone = Vec::new();
        for name in boxes.keys() {
            match cx.runtime.inspect(name) {
                Ok(found) if found.state != BoxState::Running => gone.push(name.clone()),
                Ok(_) => {}
                // One box that cannot be inspected must not hide the others.
                Err(error) => inner.notice(format!("Could not check box {name}: {error:#}")),
            }
        }
        for name in gone {
            if let Some(running) = boxes.remove(&name) {
                let folder = running.repo.display().to_string();
                // Its last output says why; the box is gone after `stop`.
                let output = cx.runtime.logs(&name, 8).unwrap_or_default();
                let output = if output.trim().is_empty() { String::new() } else { format!(" Last output of the box:\n{}", output.trim()) };
                match running.stop(&cx, session) {
                    Ok(()) => inner.notice(format!("The box for {folder} stopped by itself. Its relay and firewall rules were removed.{output}")),
                    Err(error) => inner.notice(format!("The box for {folder} stopped by itself, and cleaning up after it failed: {error:#}")),
                }
            }
        }
    }

    let records = state::list(&inner.home).map_err(text)?;
    // A push refused by the "Never" setting: the agent has work to fetch.
    for record in records.iter().filter(|record| boxes.contains_key(&record.name)) {
        for branch in push::refused(&inner.home, &record.name) {
            let first = inner.told_refused.lock().map(|mut told| told.insert((record.name.clone(), branch.clone())));
            if first.unwrap_or(false) {
                inner.notice(format!(
                    "The agent tried to push {branch} in the box for {}. Pushing is set to Never for this box; take its commits with Fetch.",
                    record.repo.display()
                ));
            }
        }
    }
    let config = config::load(&inner.home).ok();
    let views = records
        .into_iter()
        .map(|record| {
            let agent = cx.agent(record.agent.as_deref()).unwrap_or(cx.default_agent());
            let running = boxes.contains_key(&record.name);
            let hosts_pending = match (boxes.get(&record.name), &config) {
                (Some(box_), Some(config)) => {
                    let (public, private) = sandcastle::core::up::box_hosts(config, agent, &record);
                    sandcastle::core::up::allowed_hosts(&public, &private) != box_.allowed_hosts
                }
                _ => false,
            };
            let login = agent.login().filter(|_| running);
            let login_steps: Vec<LoginStepView> = login
                .map(|login| login.steps.into_iter().map(|step| LoginStepView { title: step.title, hint: step.hint }).collect())
                .unwrap_or_default();
            let login_done = if login_steps.is_empty() { 0 } else { inner.login_done(&cx, &record.name, login_steps.len()) };
            BoxView {
            needs_login: login_done < login_steps.len(),
            login_steps,
            login_done,
            agent: agent.kind().to_string(),
            agent_title: agent.title().to_string(),
            uses_vendor: agent.uses_vendor(),
            remote_url: agent.remote_url().map(str::to_string),
            has_terminal: agent.terminal().is_some(),
            running,
            push_mode: record.push.name(),
            merge: record.merge.name(),
            refused: sandcastle::relay::log::recent_refusals(&state::box_dir(&inner.home, &record.name).join("relay.log"), 5),
            // A broken request file must not hide the box.
            requests: push::pending(&inner.home, &record.name).unwrap_or_default(),
            vendor: record.vendor,
            extra_hosts: record.extra_hosts,
            private_hosts: record.private_hosts,
            hosts_pending,
            name: record.name,
            repo: record.repo.display().to_string(),
            }
        })
        .collect();
    let notices = inner.notices.lock().map(|mut notices| std::mem::take(&mut *notices)).unwrap_or_default();
    let vendors = config::load(&inner.home).map(|config| config.vendors().into_keys().collect()).unwrap_or_default();
    let vendor_failures = session
        .as_ref()
        .map(|session| session.failed_vendors().into_iter().map(|(name, error)| VendorFailure { name, error }).collect())
        .unwrap_or_default();
    Ok(Status {
        version: env!("CARGO_PKG_VERSION"),
        unlocked,
        firewall: inner.firewall,
        needs_password,
        boxes: views,
        requirements,
        notices,
        vendors,
        vendor_failures,
        service: service::state(),
        saved_keys: sandcastle::secrets::key_cache().count(),
        starting: inner.starting.lock().map(|starting| starting.clone()).unwrap_or_default(),
    })
}

/// Turn the firewall service on ("on": register, then System Settings asks
/// the owner) or off ("off"), or show its place in System Settings.
#[tauri::command]
async fn firewall_service(action: String) -> Result<service::State, String> {
    tauri::async_runtime::spawn_blocking(move || match action.as_str() {
        "on" => service::turn_on(),
        "off" => service::turn_off().map(|()| service::state()),
        "settings" => {
            service::open_settings();
            Ok(service::state())
        }
        _ => Err("unknown action".into()),
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Remove the LLM keys kept in the macOS Keychain. The next unlock reads
/// them from the vault, with the master password. Returns how many there were.
#[tauri::command]
async fn forget_keys() -> Result<usize, String> {
    tauri::async_runtime::spawn_blocking(|| sandcastle::secrets::key_cache().forget_all())
        .await
        .map_err(|error| error.to_string())?
        .map_err(text)
}

/// Run the setup check now instead of reusing the last one.
#[tauri::command]
async fn check_again(inner: Shared<'_>) -> Result<(), String> {
    let worker = Arc::clone(&inner);
    tauri::async_runtime::spawn_blocking(move || worker.requirements(true)).await.map_err(|error| error.to_string())?;
    Ok(())
}

/// Build the box image again (after a failed build), in the background.
#[tauri::command]
fn build_image(inner: Shared<'_>) {
    inner.start_image_job();
}

/// Download a signed installer from the setup list, check its checksum and
/// hand it to macOS Installer, which shows what it installs and asks for an
/// admin password. sandcastle itself installs nothing.
#[tauri::command]
async fn download_installer(inner: Shared<'_>, url: String) -> Result<(), String> {
    let sha256 = inner
        .offered_installer(&url)
        .ok_or("this installer is not part of the setup list")?;
    let folder = state::dir(&inner.home).join("downloads");
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<()> {
        use anyhow::{bail, Context};
        let name = url.rsplit('/').next().filter(|name| name.ends_with(".pkg")).context("not a .pkg URL")?;
        std::fs::create_dir_all(&folder)?;
        let file = folder.join(name);
        // macOS's own curl: follows GitHub's redirect, fails on HTTP errors.
        let fetched = std::process::Command::new("/usr/bin/curl")
            .args(["--fail", "--silent", "--show-error", "--location", "--proto", "=https", "--output"])
            .arg(&file)
            .arg(&url)
            .output()
            .context("could not start curl")?;
        if !fetched.status.success() {
            bail!("the download failed: {}", String::from_utf8_lossy(&fetched.stderr).trim());
        }
        let summed = std::process::Command::new("/usr/bin/shasum").args(["-a", "256"]).arg(&file).output()?;
        let found = String::from_utf8_lossy(&summed.stdout).split_whitespace().next().unwrap_or_default().to_string();
        if found != sha256 {
            let _ = std::fs::remove_file(&file);
            bail!("the download does not match the expected SHA-256 and was deleted (expected {sha256}, got {found})");
        }
        let opened = std::process::Command::new("open").arg(&file).status()?;
        if !opened.success() {
            bail!("could not open {}", file.display());
        }
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(text)
}

/// The Bitwarden server the CLI talks to, for the login form.
#[tauri::command]
async fn secrets_server() -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(|| Bitwarden::new().server()).await.map_err(|error| error.to_string())?.map_err(text)
}

#[derive(serde::Deserialize)]
struct LoginForm {
    email: String,
    password: String,
    method: Option<u8>,
    code: Option<String>,
}

/// Log the Bitwarden CLI in from the window. Returns "logged_in", or
/// "code_required" when the server asks for a code first. The password goes
/// to `bw` once and is not kept.
#[tauri::command]
async fn secrets_login(inner: Shared<'_>, server: String, form: LoginForm) -> Result<&'static str, String> {
    let LoginForm { email, password, method, code } = form;
    let login = Login {
        email,
        password: Secret::new(password),
        two_step: code.filter(|code| !code.trim().is_empty()).map(|code| (method.unwrap_or(0), code)),
    };
    let outcome = tauri::async_runtime::spawn_blocking(move || Bitwarden::new().log_in(&server, login))
        .await
        .map_err(|error| error.to_string())?
        .map_err(text)?;
    inner.forget_requirements();
    Ok(match outcome {
        LoginOutcome::LoggedIn => "logged_in",
        LoginOutcome::CodeRequired => "code_required",
    })
}

/// The values the settings view edits.
#[tauri::command]
fn get_settings(inner: Shared<'_>) -> Result<Settings, String> {
    config::write_default(&inner.home).map_err(text)?;
    config::settings(&inner.home, &*sandcastle::secrets::stored_keys()).map_err(text)
}

/// Save the settings view. Every problem comes back at once, one per line.
#[tauri::command]
fn save_settings(inner: Shared<'_>, settings: Settings) -> Result<(), String> {
    config::save_settings(&inner.home, &settings, &*sandcastle::secrets::stored_keys()).map_err(text)?;
    inner.forget_requirements();
    Ok(())
}

/// Put a command from the setup list on the clipboard.
#[tauri::command]
fn copy_command(inner: Shared<'_>, command: String) -> Result<(), String> {
    if !inner.offers(&Fix::Command(command.clone())) {
        return Err("this command is not part of the setup list".into());
    }
    clipboard(&command)
}

fn clipboard(command: &str) -> Result<(), String> {
    let mut child = std::process::Command::new("pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().ok_or("could not reach the clipboard")?;
        stdin.write_all(command.as_bytes()).map_err(|error| error.to_string())?;
    }
    if !child.wait().map_err(|error| error.to_string())?.success() {
        return Err("could not copy to the clipboard".into());
    }
    Ok(())
}

/// Bring up Terminal, for pasting a copied command. Types nothing into it.
#[tauri::command]
fn open_terminal() -> Result<(), String> {
    open(&["-a", "Terminal"])
}

/// Open a download page from the setup list in the default browser.
#[tauri::command]
fn open_link(inner: Shared<'_>, url: String) -> Result<(), String> {
    if !inner.offers(&Fix::Link(url.clone())) {
        return Err("this page is not part of the setup list".into());
    }
    open(&[&url])
}

/// Open the config file in the default text editor, writing the default
/// first if there is none.
#[tauri::command]
fn open_config(inner: Shared<'_>) -> Result<(), String> {
    config::write_default(&inner.home).map_err(text)?;
    let path = config::path(&inner.home);
    open(&["-t", &path.to_string_lossy()])
}

/// macOS `open`: hands a URL, a file or an app to the system.
fn open(args: &[&str]) -> Result<(), String> {
    let status = std::process::Command::new("open").args(args).status().map_err(|error| error.to_string())?;
    if !status.success() {
        return Err(format!("`open {}` failed", args.join(" ")));
    }
    Ok(())
}

/// How to run this app's own CLI from Terminal, ready to paste. The bundle
/// has it next to the app's binary (`Contents/MacOS/sandcastle`), which is
/// on no `PATH` unless the Homebrew cask linked it.
fn cli_command() -> String {
    bundled_cli().map(|cli| setup::shell_word(&cli.to_string_lossy())).unwrap_or_else(|| "sandcastle".into())
}

/// The CLI inside the app bundle, if this app has one (not in a dev build).
pub(crate) fn bundled_cli() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|folder| folder.join("sandcastle")))
        .filter(|cli| cli.is_file())
}

/// What the running command is waiting for. Takes no lock a command holds.
#[tauri::command]
fn progress(inner: Shared<'_>) -> Progress {
    inner.progress.lock().map(|progress| progress.clone()).unwrap_or_default()
}

/// The secrets phase: the firewall service, or `sudo` (Touch ID or a
/// password dialog); then the keys, from the Keychain cache or the vault.
#[tauri::command]
async fn unlock(inner: Shared<'_>, password: Option<String>) -> Result<(), String> {
    let mut slot = inner.session.lock().await;
    if slot.is_some() {
        return Ok(());
    }
    let inner = Arc::clone(&inner);
    let worker = Arc::clone(&inner);
    let session = tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<Session> {
        let inner = worker;
        let cx = inner.cx();
        inner.set_progress(UNLOCK_RUNTIME, "Starting Apple container.");
        cx.runtime.ensure_started()?;
        let mut store = match password {
            Some(password) if !password.is_empty() => Bitwarden::with_password(Secret::new(password)),
            _ => Bitwarden::new(),
        };
        let add_anchor = !sandcastle::firewall::anchor_configured().unwrap_or(false);
        let link_cli = bundled_cli().is_some_and(|cli| sandcastle::firewall::cli_link_needed(&cli));
        let message = askpass_unlock(add_anchor, link_cli);
        let askpass = if inner.firewall { Some(write_askpass(&inner.home, "askpass.sh", &message)?) } else { None };
        let prompt = askpass.as_deref().map(Prompt::Askpass);
        let cli = bundled_cli();
        Session::open(&cx, &mut store, prompt, cli.as_deref(), &|step| {
            let number = match step {
                Step::Service | Step::Sudo => UNLOCK_SUDO,
                Step::Secrets => UNLOCK_SECRETS,
            };
            inner.set_progress(number, step.text())
        })
    })
    .await;
    inner.set_progress(0, "");
    let session = session.map_err(|error| error.to_string())?.map_err(text)?;
    *slot = Some(Arc::new(session));
    Ok(())
}

async fn current_session(inner: &Inner) -> Result<Arc<Session>, String> {
    inner.session.lock().await.clone().ok_or_else(|| "sandcastle is locked; unlock it first".to_string())
}

/// Start the box for the repo that contains `path`. `agent` and `vendor`
/// are chosen for a new box and remembered; later starts leave them out.
#[tauri::command]
async fn start_box(inner: Shared<'_>, path: String, vendor: Option<String>, agent: Option<String>) -> Result<(), String> {
    let session = current_session(&inner).await?;
    let name = state::box_name(&state::box_root(Path::new(&path)).map_err(text)?);
    {
        let mut starting = inner.starting.lock().map_err(|_| "internal error".to_string())?;
        if starting.contains_key(&name) {
            return Err("this box is already starting".into());
        }
        starting.insert(name.clone(), "Checking the box image".into());
    }
    let started = start_one(&inner, &session, &name, path, vendor, agent).await;
    inner.set_starting(&name, None);
    started
}

async fn start_one(
    inner: &Arc<Inner>,
    session: &Session,
    name: &str,
    path: String,
    vendor: Option<String>,
    agent: Option<String>,
) -> Result<(), String> {
    if inner.boxes.lock().await.contains_key(name) {
        return Err("this box is already running".into());
    }
    // Blocking: the first box of an agent builds its image, which takes minutes.
    let worker = Arc::clone(inner);
    let plan = tauri::async_runtime::spawn_blocking(move || {
        up::plan(&worker.cx(), Path::new(&path), vendor.as_deref(), agent.as_deref())
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(text)?;
    for note in plan.notes() {
        inner.notice(format!("Not in the box: {note}"));
    }
    let cx = inner.cx();
    let running = up::start(&cx, session, plan, &|stage| inner.set_starting(name, Some(stage))).await.map_err(text)?;
    if let Ok(mut seen) = inner.logged_in.lock() {
        seen.remove(&running.name);
    }
    // A new run of the box starts with a clean slate of refused pushes.
    if let Ok(mut told) = inner.told_refused.lock() {
        told.retain(|(name, _)| name != &running.name);
    }
    inner.boxes.lock().await.insert(running.name.clone(), running);
    Ok(())
}

#[tauri::command]
async fn stop_box(inner: Shared<'_>, name: String) -> Result<(), String> {
    let session = current_session(&inner).await?;
    let running = inner.boxes.lock().await.remove(&name).ok_or("this box is not running")?;
    running.stop(&inner.cx(), &session).map_err(text)
}

/// Delete a box: its clone, sessions and caches (both volumes), its network
/// and its state. A running box is stopped first. The host folder is never
/// touched.
#[tauri::command]
async fn delete_box(inner: Shared<'_>, name: String) -> Result<(), String> {
    let cx = inner.cx();
    // Lock order everywhere: session first, then boxes.
    let session = inner.session.lock().await.clone();
    let running = inner.boxes.lock().await.remove(&name);
    if let (Some(running), Some(session)) = (running, session) {
        running.stop(&cx, &session).map_err(text)?;
    }
    let record = state::load(&inner.home, &name).map_err(text)?.ok_or("this box no longer exists")?;
    lifecycle::delete(&cx, &record).map_err(text)
}

/// Open the chat in the default browser, through a fresh one-time link, or
/// the agent's own service (Claude Code: the Claude app's web page).
#[tauri::command]
async fn open_chat(inner: Shared<'_>, name: String) -> Result<(), String> {
    let boxes = inner.boxes.lock().await;
    let running = boxes.get(&name).ok_or("this box is not running")?;
    let url = running.open_url(&inner.cx()).map_err(text)?;
    open(&[&url]).map_err(|_| "could not open the browser".to_string())
}

/// Open a new Terminal window that logs a Claude Code box in (`login`) or
/// runs Claude Code in it (`terminal`). The login needs a terminal; the app
/// cannot do it in its window. A `.command` file opens in a new window and
/// runs there, without asking for permission to control Terminal. Returns
/// the command, to show it.
#[tauri::command]
async fn box_terminal(inner: Shared<'_>, name: String, purpose: String) -> Result<String, String> {
    let repo = running_repo(&inner, &name).await?;
    let subcommand = match purpose.as_str() {
        "login" => "claude-login",
        "terminal" => "claude",
        _ => return Err("unknown purpose".into()),
    };
    let command = format!("{} {subcommand} --path {}", cli_command(), setup::shell_word(&repo.to_string_lossy()));
    let file = state::box_dir(&inner.home, &name).join(format!("{subcommand}.command"));
    std::fs::create_dir_all(file.parent().ok_or("no folder for the box")?).map_err(|error| error.to_string())?;
    std::fs::write(&file, format!("#!/bin/bash\n{command}\n")).map_err(|error| error.to_string())?;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).map_err(|error| error.to_string())?;
    open(&["-a", "Terminal", &file.to_string_lossy()])?;
    Ok(command)
}

#[tauri::command]
async fn fetch(inner: Shared<'_>, name: String) -> Result<Vec<String>, String> {
    let repo = inner.boxes.lock().await.get(&name).ok_or("this box is not running")?.repo.clone();
    git::fetch_refs(&inner.cx(), &repo).map_err(text)
}

/// Set what `git push` in a box leads to. Applies at once, also while it runs.
#[tauri::command]
async fn set_push_mode(inner: Shared<'_>, name: String, mode: String) -> Result<(), String> {
    let mode = PushMode::parse(&mode).ok_or("unknown push mode")?;
    push::set_mode(&inner.home, &name, mode).map_err(text)
}

async fn running_repo(inner: &Inner, name: &str) -> Result<PathBuf, String> {
    Ok(inner.boxes.lock().await.get(name).ok_or("this box is not running")?.repo.clone())
}

/// Fetch from the box and describe what publishing `branch` would add.
/// `repo` names the repo in a box whose folder holds several.
#[tauri::command]
async fn review_push(inner: Shared<'_>, name: String, repo: Option<String>, branch: String) -> Result<push::Summary, String> {
    let folder = running_repo(&inner, &name).await?;
    push::review(&inner.cx(), &folder, repo.as_deref(), &branch).map_err(text)
}

/// Publish `branch` from this Mac as sandcastle/<branch>. Returns what the
/// remote said, which often has a link to open a pull request.
#[tauri::command]
async fn approve_push(inner: Shared<'_>, name: String, repo: Option<String>, branch: String) -> Result<String, String> {
    let folder = running_repo(&inner, &name).await?;
    let published = push::approve(&inner.cx(), &folder, repo.as_deref(), &branch).map_err(text)?;
    Ok(published.report(&push::label(repo.as_deref(), &branch)))
}

/// Set what follows a publish for a box: "off", "checks" or "always".
/// Returns what to expect for each of its repos.
#[tauri::command]
async fn set_box_merge(inner: Shared<'_>, name: String, mode: String) -> Result<Vec<String>, String> {
    let mode = MergeMode::parse(&mode).ok_or("unknown merge setting")?;
    let record = state::load(&inner.home, &name).map_err(text)?.ok_or("this box no longer exists")?;
    let home = inner.home.clone();
    // Asks GitHub whether merging can work (owner answer 62): network, so not here.
    tauri::async_runtime::spawn_blocking(move || push::set_merging(&home, &name, &record.repo, mode))
        .await
        .map_err(|error| error.to_string())?
        .map_err(text)
}

/// Change the vendor of a stopped box; it applies at its next start.
#[tauri::command]
async fn set_box_vendor(inner: Shared<'_>, name: String, vendor: String) -> Result<(), String> {
    if inner.boxes.lock().await.contains_key(&name) {
        return Err("stop the box first; the vendor applies when it starts".into());
    }
    let cx = inner.cx();
    let agent = cx.box_agent(&name).map_err(text)?;
    if !agent.uses_vendor() {
        return Err(format!("{} boxes use no vendor", agent.title()));
    }
    let vendors: Vec<String> = config::load(&inner.home).map_err(text)?.vendors().into_keys().collect();
    let vendor = up::choose_vendor(&vendors, Some(&vendor), None).map_err(text)?;
    state::update(&inner.home, &name, |record| record.vendor = Some(vendor)).map_err(text)
}

/// Set the hosts this box may reach on top of the config's lists: public
/// ones and ones on the owner's network. They apply at the box's next start.
#[tauri::command]
fn set_box_hosts(inner: Shared<'_>, name: String, hosts: Vec<String>, private: Vec<String>) -> Result<(), String> {
    let clean = config::clean_hosts(&hosts).map_err(text)?;
    let private = config::clean_hosts(&private).map_err(text)?;
    state::update(&inner.home, &name, |record| {
        record.extra_hosts = clean;
        record.private_hosts = private;
    })
    .map_err(text)
}

/// Read the vendors and their keys again, after a key failed at unlock or
/// the settings changed. Asks for the master password again.
#[tauri::command]
async fn retry_vendors(inner: Shared<'_>, password: Option<String>) -> Result<(), String> {
    let session = current_session(&inner).await?;
    let worker = Arc::clone(&inner);
    tauri::async_runtime::spawn_blocking(move || {
        let mut store = match password {
            Some(password) if !password.is_empty() => Bitwarden::with_password(Secret::new(password)),
            _ => Bitwarden::new(),
        };
        session.reload_vendors(&worker.cx(), &mut store)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(text)
}

/// Drop the agent's request without publishing.
#[tauri::command]
async fn deny_push(inner: Shared<'_>, name: String, repo: Option<String>, branch: String) -> Result<(), String> {
    push::dismiss(&inner.home, &name, repo.as_deref(), &branch).map_err(text)
}

/// Stop every box, drop the secrets and remove the firewall rules.
#[tauri::command]
async fn lock(inner: Shared<'_>) -> Result<(), String> {
    let failures = lock_all(&inner).await;
    if failures.is_empty() {
        Ok(())
    } else {
        // The session is gone all the same; a box that still runs is then
        // blocked completely by the firewall helper (it fails closed).
        Err(format!("Locked, but not every box could be stopped. {}", failures.join(" ")))
    }
}

/// Returns what could not be stopped.
async fn lock_all(inner: &Inner) -> Vec<String> {
    let mut failures = Vec::new();
    let mut slot = inner.session.lock().await;
    if let Some(session) = slot.as_ref() {
        for (name, running) in inner.boxes.lock().await.drain() {
            if let Err(error) = running.stop(&inner.cx(), session) {
                failures.push(format!("Box {name}: {error:#}."));
            }
        }
    }
    // Dropping the session ends the root helper, which removes its rules.
    *slot = None;
    failures
}

/// The search path for `container`, `bw` and what they start themselves.
/// An app started from Finder gets only the system folders, without
/// Homebrew's and without `/usr/local/bin`, where Apple `container` lives.
fn search_path(current: &str) -> String {
    let mut folders: Vec<&str> = current.split(':').filter(|folder| !folder.is_empty()).collect();
    for folder in ["/opt/homebrew/bin", "/usr/local/bin"] {
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders.join(":")
}

fn main() {
    // Before anything else runs: no other thread reads the environment yet.
    let path = search_path(&std::env::var("PATH").unwrap_or_default());
    std::env::set_var("PATH", path);
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set"));
    let firewall = !std::env::args().any(|argument| argument == "--no-firewall");
    let inner = Arc::new(Inner { home, firewall, 
        session: Mutex::new(None),
        boxes: Mutex::new(HashMap::new()),
        progress: Default::default(),
        notices: Default::default(),
        told_refused: Default::default(),
        requirements: Default::default(),
        image_job: std::sync::Mutex::new(ImageJob::NotStarted),
        logged_in: std::sync::Mutex::new(HashSet::new()),
        starting: Default::default(),
    });

    let on_exit = Arc::clone(&inner);
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(inner)
        // The window opens hidden and shows itself once the page has drawn,
        // so it never shows black. Should the page fail, it shows anyway.
        .setup(|app| {
            if let Some(window) = tauri::Manager::get_webview_window(app, "main") {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(3));
                    let _ = window.show();
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![status, check_again, build_image, download_installer, secrets_server, secrets_login, get_settings, save_settings, copy_command, open_terminal, open_link, open_config, progress, unlock, start_box, stop_box, delete_box, open_chat, box_terminal, set_push_mode, set_box_merge, set_box_vendor, set_box_hosts, retry_vendors, firewall_service, forget_keys, review_push, approve_push, deny_push, fetch, lock])
        .build(tauri::generate_context!())
        .expect("the app could not start")
        .run(move |_, event| {
            if let tauri::RunEvent::Exit = event {
                let _ = tauri::async_runtime::block_on(lock_all(&on_exit));
            }
        });
}

#[cfg(test)]
mod tests {
    use super::search_path;

    #[test]
    fn askpass_scripts_are_shell_that_shows_the_fixed_text() {
        let home = std::env::temp_dir().join(format!("sandcastle-askpass-{}", std::process::id()));
        for (anchor, link) in [(false, false), (true, false), (false, true), (true, true)] {
            let message = &super::askpass_unlock(anchor, link);
            assert!(!message.contains(['"', '\'', '\\']), "the text is pasted into quotes");
            let path = super::write_askpass(&home, "askpass.sh", message).unwrap();
            let script = std::fs::read_to_string(&path).unwrap();
            assert!(script.starts_with("#!/bin/sh\nexec /usr/bin/osascript \\\n"), "{script}");
            assert!(script.contains(&format!("display dialog \"{message}\" default answer \"\" with hidden answer")), "{script}");
            let syntax = std::process::Command::new("sh").arg("-n").arg(&path).status().unwrap();
            assert!(syntax.success());
        }
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn search_path_gains_the_missing_folders_once() {
        assert_eq!(search_path("/usr/bin:/bin"), "/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin");
        assert_eq!(search_path("/usr/local/bin:/usr/bin"), "/usr/local/bin:/usr/bin:/opt/homebrew/bin");
        assert_eq!(search_path(""), "/opt/homebrew/bin:/usr/local/bin");
    }
}

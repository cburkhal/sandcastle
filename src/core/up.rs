//! Starting a box with its relay, and `sandcastle up` on top of that.
//!
//! Order matters and follows CLAUDE.md section 4:
//! 1. everything that can fail without a box (repo, image) and the session,
//!    which is the only part that may ask for a password,
//! 2. network and volumes,
//! 3. the box, whose entrypoint waits for the relay,
//! 4. firewall rules and the relay's box-side listeners, which need the
//!    running box,
//! 5. the UI gateway and the one-time login link.

use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use hyper::StatusCode;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::config::{self, Config};
use super::git;
use super::lifecycle::{self, App};
use super::push::{self, Answer};
use super::session::Session;
use super::state::{self, BoxRecord};
use crate::agent::Agent;
use crate::firewall::{self, Prompt};
use crate::relay::control::Control;
use crate::relay::egress::Egress;
use crate::relay::llm::{KeyRefused, LlmRelay};
use crate::relay::log::Log;
use crate::relay::ui::UiGateway;
use crate::relay::{self, http};
use crate::runtime::{BoxSpec, BoxState, Mount, Network};
use crate::secrets::SecretStore;

/// Ports of the relay on the box network's gateway address.
const LLM_PORT: u16 = 4180;
const EGRESS_PORT: u16 = 4181;
/// Requests to sandcastle itself: "publish this branch" (`relay::control`).
const CONTROL_PORT: u16 = 4182;

pub struct Options {
    pub open_browser: bool,
    /// Load pf rules for the box. Off only for testing without root.
    pub firewall: bool,
    /// The vendor to use and remember; see [`plan`].
    pub vendor: Option<String>,
    /// The agent of a new box; see [`plan`].
    pub agent: Option<String>,
}

/// What is known about a box before anything is created or asked.
pub struct Plan {
    repo: PathBuf,
    /// The agent the box runs, by kind.
    agent: String,
    /// The vendor the box uses, checked against the config; `None` for an
    /// agent that brings its own model access.
    vendor: Option<String>,
    /// The host repos the box clones: the folder, or the repos directly in it.
    sources: Vec<git::Source>,
    /// Repos in the folder that are left out, and why.
    notes: Vec<String>,
    name: String,
    image_tag: String,
    image_digest: String,
}

/// Check everything that needs neither a password nor a box, and build the
/// agent's image if it is missing. `agent` picks the agent of a new box; a
/// box keeps the one it was created with. `vendor` picks the box's vendor
/// and is remembered; without it the box keeps the one it had, or gets the
/// only one there is.
pub fn plan(cx: &App, path: &Path, vendor: Option<&str>, agent: Option<&str>) -> Result<Plan> {
    let repo = state::box_root(path)?;
    let (sources, notes) = git::sources(&repo)?;
    let name = state::box_name(&repo);
    let record = state::load(cx.home, &name)?;
    let kind = choose_agent(agent, record.as_ref().and_then(|record| record.agent.as_deref()), cx.default_agent().kind())?;
    let agent = cx.agent(Some(&kind))?;
    let vendor = if agent.uses_vendor() {
        Some(choose_vendor(
            &config::load(cx.home)?.vendors().into_keys().collect::<Vec<_>>(),
            vendor,
            record.as_ref().and_then(|record| record.vendor.as_deref()),
        )?)
    } else if let Some(vendor) = vendor {
        bail!("{} boxes use no vendor (asked for {vendor})", agent.title());
    } else {
        None
    };
    if cx.runtime.inspect(&name)?.state == BoxState::Running {
        bail!("box {name} is already running; stop it with `sandcastle down`");
    }
    let image = agent.image();
    // Building needs no root and no secret, only time: done here instead of
    // sending the owner to `init`.
    let image_digest = match cx.runtime.image_digest(&image.tag)? {
        Some(digest) => digest,
        None => lifecycle::build_image(cx, agent)?,
    };
    Ok(Plan { repo, agent: kind, vendor, sources, notes, name, image_tag: image.tag, image_digest })
}

impl Plan {
    /// Repos in the box's folder that it leaves out, each with the reason,
    /// for the owner to see before the box starts.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }
}

/// The agent for a box: its own if it has one (it cannot change, its home
/// volume belongs to it), else the one asked for, else the default.
pub fn choose_agent(asked: Option<&str>, kept: Option<&str>, default: &str) -> Result<String> {
    match (asked, kept) {
        (Some(asked), Some(kept)) if asked != kept => {
            bail!("this box runs {kept}; to use {asked} instead, delete the box (`sandcastle reset`) and start it again")
        }
        _ => Ok(kept.or(asked).unwrap_or(default).to_string()),
    }
}

/// The vendor for a box: the one asked for, else the box's own, else the
/// only one there is.
pub fn choose_vendor(vendors: &[String], asked: Option<&str>, kept: Option<&str>) -> Result<String> {
    let known = |name: &str| vendors.iter().any(|vendor| vendor == name);
    let list = vendors.join(", ");
    match (asked, kept) {
        (Some(name), _) if known(name) => Ok(name.to_string()),
        (Some(name), _) => bail!("there is no vendor named {name} (configured: {list})"),
        (None, Some(name)) if known(name) => Ok(name.to_string()),
        (None, Some(name)) if vendors.len() != 1 => {
            bail!("this box's vendor {name} is no longer configured; pick one of: {list}")
        }
        _ => match vendors {
            [only] => Ok(only.clone()),
            [] => bail!(
                "OpenCode boxes need an LLM gateway, and none is configured: add a vendor in the app's settings or with \
                 `sandcastle key set <name> --url https://<gateway-host>`, or start a Claude (subscription) box instead"
            ),
            _ => bail!("several vendors are configured ({list}); choose one for this box"),
        },
    }
}

/// The hosts a box may reach: the config's list, then the box's own.
pub fn allowed_hosts(global: &[String], extra: &[String]) -> Vec<String> {
    let mut all = global.to_vec();
    for host in extra {
        if !all.contains(host) {
            all.push(host.clone());
        }
    }
    all
}

/// What a box may reach: public hosts (the config's allowlist, the agent's
/// own hosts, the box's extra hosts) and hosts on the owner's network.
pub fn box_hosts(config: &Config, agent: &dyn Agent, record: &BoxRecord) -> (Vec<String>, Vec<String>) {
    let mut global = config.egress.allow.clone();
    global.extend(agent.hosts().iter().map(|host| host.to_string()));
    (allowed_hosts(&global, &record.extra_hosts), allowed_hosts(&config.egress.private, &record.private_hosts))
}

/// A box that is up, with its relay. Stop it with [`RunningBox::stop`].
pub struct RunningBox {
    pub name: String,
    pub repo: PathBuf,
    /// The repos the box holds by folder name, when its folder holds several.
    pub repos: Vec<String>,
    /// Whether the box has any host repo to fetch into.
    pub has_repo: bool,
    /// The agent the box runs, by kind.
    pub agent: String,
    /// `None` for an agent that brings its own model access.
    pub vendor: Option<String>,
    pub allowed_hosts: Vec<String>,
    /// The chat on `127.0.0.1`, for an agent with a web UI.
    pub ui_port: Option<u16>,
    ui: Option<Arc<UiGateway>>,
    llm: Option<Arc<LlmRelay>>,
    log: Log,
    tasks: Vec<JoinHandle<()>>,
    /// The agent's API in the box, and the password only sandcastle knows.
    agent_address: Option<SocketAddr>,
    password: String,
}

impl RunningBox {
    /// A one-time link that logs the browser in and lands in a chat. Each
    /// call replaces the last unused link. Only for an agent with a web UI.
    pub fn login_url(&self, cx: &App) -> Result<String> {
        let agent = cx.agent(Some(&self.agent))?;
        let (Some(ui), Some(web), Some(address), Some(port)) = (&self.ui, agent.web_ui(), self.agent_address, self.ui_port)
        else {
            bail!("{} has no chat page on this Mac", agent.title());
        };
        let authorization = format!("Basic {}", http::base64(format!("{}:{}", web.api_user, self.password).as_bytes()));
        let api = |method: &str, path: &str, body: &str| agent_api(address, &authorization, method, path, body);
        let landing = agent.landing_path(&format!("http://127.0.0.1:{port}"), &api);
        ui.new_login_url(&landing)
    }

    /// Where the owner talks to the agent: the one-time chat link, or the
    /// agent's own service for an agent without a web UI.
    pub fn open_url(&self, cx: &App) -> Result<String> {
        let agent = cx.agent(Some(&self.agent))?;
        match agent.remote_url() {
            Some(url) if self.ui.is_none() => {
                // Straight to the session when the box printed its link.
                let output = cx.runtime.logs(&self.name, 2000).unwrap_or_default();
                Ok(agent.session_url(&output).unwrap_or_else(|| url.to_string()))
            }
            _ => self.login_url(cx),
        }
    }

    /// Whether the agent still waits for its own login in the box.
    pub fn needs_login(&self, cx: &App) -> Result<bool> {
        needs_login(cx, &self.name)
    }

    pub fn llm_requests(&self) -> u64 {
        self.llm.as_ref().map(|llm| llm.request_count()).unwrap_or(0)
    }

    /// Stop the relay and the box, then remove the box's firewall rules.
    pub fn stop(self, cx: &App, session: &Session) -> Result<()> {
        self.log.line("up: stopping");
        // Removing the box drops its output; keep the end of it for later.
        if let Ok(output) = cx.runtime.logs(&self.name, 200) {
            let _ = fs::write(state::box_dir(cx.home, &self.name).join("box.log"), output);
        }
        for task in &self.tasks {
            task.abort();
        }
        // The rules go only once the box is gone. If it could not be
        // stopped, they stay and the helper blocks the box when it ends.
        lifecycle::stop(cx, &self.name)?;
        session.firewall_unload(&self.name)
    }
}

/// Whether the running box `name` waits for its agent's own login.
pub fn needs_login(cx: &App, name: &str) -> Result<bool> {
    Ok(login_progress(cx, name)?.is_some_and(|(done, all)| done < all))
}

/// How many of the agent's login steps are done in the running box `name`,
/// and how many there are; `None` for an agent without a login.
pub fn login_progress(cx: &App, name: &str) -> Result<Option<(usize, usize)>> {
    let Some(login) = cx.box_agent(name)?.login() else {
        return Ok(None);
    };
    let output = cx.runtime.exec(name, &login.progress, None)?;
    let done = output.stdout.trim().parse::<usize>().unwrap_or(0);
    Ok(Some((done.min(login.steps.len()), login.steps.len())))
}

/// Run the agent's login on this terminal, attached to the running box.
pub fn log_in(cx: &App, path: &Path) -> Result<()> {
    let name = state::box_name(&state::box_root(path)?);
    let agent = cx.box_agent(&name)?;
    let login = agent.login().ok_or_else(|| anyhow!("{} needs no login of its own", agent.title()))?;
    if cx.runtime.inspect(&name)?.state != BoxState::Running {
        bail!("box {name} is not running; start it first");
    }
    if !cx.runtime.exec_terminal(&name, &login.command)? || needs_login(cx, &name)? {
        bail!("the login did not finish; run this command again");
    }
    println!("Logged in. The box starts {} for the Claude app now.", agent.title());
    Ok(())
}

/// The agent's terminal UI, on this terminal, attached to the running box.
pub fn terminal(cx: &App, path: &Path) -> Result<()> {
    let name = state::box_name(&state::box_root(path)?);
    let agent = cx.box_agent(&name)?;
    let command = agent.terminal().ok_or_else(|| anyhow!("{} has no terminal UI", agent.title()))?;
    if cx.runtime.inspect(&name)?.state != BoxState::Running {
        bail!("box {name} is not running; start it first");
    }
    if needs_login(cx, &name)? {
        bail!("the box is not logged in yet; run `sandcastle claude-login` first");
    }
    cx.runtime.exec_terminal(&name, &command)?;
    Ok(())
}

/// What a box start is doing, for a front end that shows it.
pub type OnStep<'a> = &'a (dyn Fn(&str) + Sync);

/// Start the box for `plan` in `session`. Prompts for nothing. `step` is told
/// each stage as it begins.
pub async fn start(cx: &App<'_>, session: &Session, plan: Plan, step: OnStep<'_>) -> Result<RunningBox> {
    let Plan { repo, agent: kind, vendor, sources, name, image_tag, image_digest, .. } = plan;
    let agent = cx.agent(Some(&kind))?;
    let box_dir = state::box_dir(cx.home, &name);
    // Start from an empty config folder: files of an earlier agent must not stay.
    let _ = fs::remove_dir_all(box_dir.join("config"));
    fs::create_dir_all(box_dir.join("config"))?;
    let log = Log::to_file(&box_dir.join("relay.log"), true)?;
    log.line(&format!("up: starting box {name} ({})", agent.title()));

    let (llm, models) = match &vendor {
        Some(vendor) => {
            let gateway_of_vendor = session.gateway(vendor)?;
            let llm = Arc::new(LlmRelay::new(&gateway_of_vendor.base_url, &gateway_of_vendor.key, log.clone())?);
            let models = match llm.models().await {
                Ok(models) => models,
                Err(error) => {
                    if error.downcast_ref::<KeyRefused>().is_some() {
                        // Forget a cached copy, so the next read takes the vault's.
                        session.key_refused(vendor);
                        if gateway_of_vendor.from_cache {
                            return Err(error.context(format!(
                                "vendor {vendor}: the key came from the macOS Keychain and was removed there; \
                                 start again to read the current one from the vault"
                            )));
                        }
                    }
                    return Err(error.context(format!("vendor {vendor}")));
                }
            };
            println!("LLM gateway of vendor {vendor} reachable, {} models.", models.len());
            (Some(llm), models)
        }
        None => (None, Vec::new()),
    };

    let last = state::load(cx.home, &name)?;
    // The owner's setting for this box survives restarts.
    let push_mode = last.as_ref().map(|record| record.push).unwrap_or_default();
    let merge = last.as_ref().map(|record| record.merge).unwrap_or_default();
    let extra_hosts = last.as_ref().map(|record| record.extra_hosts.clone()).unwrap_or_default();
    let private_hosts = last.as_ref().map(|record| record.private_hosts.clone()).unwrap_or_default();
    let last_port = last.and_then(|record| record.ui_port);
    // The chat's port: the one from the last start if it is still free, so
    // the browser sees the same site again. Fixed before the box starts.
    let ui_listener = match agent.web_ui() {
        Some(_) => {
            let listener = match last_port {
                Some(port) => TcpListener::bind(("127.0.0.1", port)).await.ok(),
                None => None,
            };
            Some(match listener {
                Some(listener) => listener,
                None => TcpListener::bind("127.0.0.1:0").await.context("could not listen on 127.0.0.1")?,
            })
        }
        None => None,
    };
    let ui_port = match &ui_listener {
        Some(listener) => Some(listener.local_addr()?.port()),
        None => last_port,
    };

    // --- 2. Network and volumes. ---
    step("Preparing network and volumes");
    let record = BoxRecord {
        name: name.clone(),
        repo,
        image_digest,
        ui_port,
        push: push_mode,
        merge,
        vendor,
        extra_hosts,
        private_hosts,
        agent: Some(kind.clone()),
    };
    // Read now, not at unlock: Settings saved since then apply to this start.
    let config = config::load(cx.home)?;
    let (public, private) = box_hosts(&config, agent, &record);
    // Everything the box may reach, for the agent's instructions and the app.
    let allow = allowed_hosts(&public, &private);
    state::save(cx.home, &record)?;
    // A stopped leftover from a crashed run would block the name.
    cx.runtime.remove(&name)?;
    cx.runtime.network_create(&record.network())?;
    let network = cx
        .runtime
        .network_inspect(&record.network())?
        .ok_or_else(|| anyhow!("network {} vanished right after it was created", record.network()))?;
    let gateway: IpAddr = network.gateway.parse().context("the runtime reported an invalid gateway address")?;
    lifecycle::prepare_volumes(cx, agent, &record, &image_tag)?;

    // The read-only config mount: the agent's configuration with the
    // instructions every chat starts with, and the Git helper for `git push`.
    let instructions = push::instructions(&sources, &allow, agent.login().is_some());
    let egress_hosts = (public, private);
    let llm_url = llm.as_ref().map(|_| format!("http://{gateway}:{LLM_PORT}/v1"));
    for file in agent.config(llm_url.as_deref(), &models, &instructions) {
        fs::write(box_dir.join("config").join(file.name), file.content)?;
    }
    let helper = box_dir.join("config/bin").join(push::HELPER_NAME);
    fs::create_dir_all(helper.parent().expect("the helper has a folder"))?;
    fs::write(&helper, push::helper_script(&gateway.to_string(), CONTROL_PORT))?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755))?;
    let fetcher = box_dir.join("config/bin").join(push::FETCH_NAME);
    fs::write(&fetcher, push::fetch_script(&gateway.to_string(), CONTROL_PORT))?;
    fs::set_permissions(&fetcher, fs::Permissions::from_mode(0o755))?;

    // --- 3. The box. From here on, failures must remove it again. ---
    step("Starting the box");
    let password = relay::random_token(32)?;
    let spec = box_spec(
        agent,
        &config,
        &record,
        &image_tag,
        &box_dir.join("config"),
        &sources,
        gateway,
        llm.is_some(),
        &password,
    );
    cx.runtime.run(&spec)?;

    let mut tasks = Vec::new();
    let served = serve(
        cx, session, agent, &record, &egress_hosts, gateway, &network.subnet, llm.clone(), log.clone(), ui_listener, &password,
        &sources, &mut tasks, step,
    )
    .await;
    match served {
        Ok((ui, agent_address)) => Ok(RunningBox {
            name,
            repo: record.repo,
            repos: sources.iter().filter_map(|source| source.name.clone()).collect(),
            has_repo: !sources.is_empty(),
            agent: kind,
            vendor: record.vendor,
            allowed_hosts: allow,
            ui_port,
            ui,
            llm,
            log,
            tasks,
            agent_address,
            password,
        }),
        Err(error) => {
            for task in &tasks {
                task.abort();
            }
            if lifecycle::stop(cx, &name).is_ok() {
                let _ = session.firewall_unload(&name);
            }
            Err(error)
        }
    }
}

/// The control port's answer for what the gate decided.
fn reply(answer: Answer) -> (StatusCode, String) {
    match answer {
        Answer::Published(message) => (StatusCode::OK, message),
        Answer::Queued(message) => (StatusCode::ACCEPTED, message),
        Answer::Refused(message) => (StatusCode::FORBIDDEN, message),
        Answer::Failed(message) => (StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve(
    cx: &App<'_>,
    session: &Session,
    agent: &dyn Agent,
    record: &BoxRecord,
    (public, private): &(Vec<String>, Vec<String>),
    gateway: IpAddr,
    subnet: &str,
    llm: Option<Arc<LlmRelay>>,
    log: Log,
    ui_listener: Option<TcpListener>,
    password: &str,
    sources: &[git::Source],
    tasks: &mut Vec<JoinHandle<()>>,
    step: OnStep<'_>,
) -> Result<(Option<Arc<UiGateway>>, Option<SocketAddr>)> {
    let name = &record.name;
    let failed = |error: anyhow::Error| {
        let logs = cx.runtime.logs(name, 20).unwrap_or_default();
        error.context(format!("box {name} did not come up. Last output of the box:\n{logs}"))
    };

    // --- 4. Firewall rules, then the relay's box-side listeners. ---
    step("Loading firewall rules and the relay");
    // The agent waits for the relay, so it starts only after the rules are in place.
    let box_ip = box_address(cx, name).await.map_err(failed)?;
    let wait = Duration::from_secs(20);
    let web = agent.web_ui();
    if session.has_firewall() {
        let interface = host_interface(gateway, wait).await?;
        let ports: &[u16] = if llm.is_some() { &[LLM_PORT, EGRESS_PORT, CONTROL_PORT] } else { &[EGRESS_PORT, CONTROL_PORT] };
        let confinement = firewall::Confinement {
            interface: interface.clone(),
            subnet: subnet.to_string(),
            gateway,
            relay_ports: ports.to_vec(),
            agent_port: web.as_ref().map(|web| web.port),
        };
        session.firewall_load(name, &confinement)?;
        log.line(&format!("up: firewall rules loaded on {interface}"));
    }
    // The box's clone must exist before the agent starts in it.
    step("Updating the box's clone");
    git::seed(cx, name, sources).map_err(failed)?;

    if let Some(llm) = llm {
        let llm_listener = relay::bind_on_gateway(SocketAddr::new(gateway, LLM_PORT), wait).await?;
        tasks.push(tokio::spawn(http::serve(llm_listener, Some(box_ip), log.clone(), move |request| {
            llm.clone().handle(request)
        })));
    }
    let control_listener = relay::bind_on_gateway(SocketAddr::new(gateway, CONTROL_PORT), wait).await?;
    // Bound last: the agent waits for this port, so everything else is ready by then.
    let egress_listener = relay::bind_on_gateway(SocketAddr::new(gateway, EGRESS_PORT), wait).await?;
    // Only the box may use them; the host sees the box's own address (spike item 1).
    let egress = Arc::new(Egress::new(public, private, Some(box_ip), log.clone()));
    tasks.push(tokio::spawn(egress.serve(egress_listener)));

    // `git push` in the box arrives here; the gate decides by the box's mode.
    // `sandcastle-fetch` too: the Mac fetches the owner's remote for it.
    let gate = Arc::new(push::Gate::new(cx, name, sources, log.clone()));
    let fetch_gate = gate.clone();
    let control = Arc::new(Control::new(
        move |request| reply(gate.request(request)),
        move |repo| reply(fetch_gate.fetch(repo)),
        log.clone(),
    ));
    tasks.push(tokio::spawn(http::serve(control_listener, Some(box_ip), log.clone(), move |request| {
        control.clone().handle(request)
    })));

    // --- 5. The agent starts once the relay answers; then the UI gateway. ---
    step("Waiting for the agent");
    let (Some(web), Some(ui_listener)) = (web, ui_listener) else {
        // No web UI to wait for. A logged-in agent that fails at once should
        // fail the start, with its output, not stop silently a moment later.
        if !needs_login(cx, name).map_err(failed)? {
            tokio::time::sleep(Duration::from_secs(8)).await;
            if cx.runtime.inspect(name)?.state != BoxState::Running {
                return Err(failed(anyhow!("{} stopped right after it started", agent.title())));
            }
        }
        return Ok((None, None));
    };
    wait_until_healthy(cx, name, box_ip, web.port, web.health_path).await.map_err(failed)?;
    let agent_address = SocketAddr::new(box_ip, web.port);
    let ui_port = ui_listener.local_addr()?.port();
    let ui = Arc::new(UiGateway::new(
        ui_port,
        agent_address,
        web.api_user,
        password,
        relay::random_token(32)?,
        relay::random_token(32)?,
        log.clone(),
    ));
    let handler = ui.clone();
    tasks.push(tokio::spawn(http::serve(ui_listener, None, log, move |request| handler.clone().handle(request))));
    Ok((Some(ui), Some(agent_address)))
}

/// `sandcastle up`: one session, one box, until Ctrl-C.
pub async fn run(cx: &App<'_>, store: &mut dyn SecretStore, path: &Path, options: Options) -> Result<()> {
    let plan = plan(cx, path, options.vendor.as_deref(), options.agent.as_deref())?;
    for note in plan.notes() {
        eprintln!("Note: {note}");
    }
    if !options.firewall {
        eprintln!("WARNING: --no-firewall: the box can reach other services on this Mac, and");
        eprintln!("         devices on your network may be able to reach the box.");
    }
    let session = Session::open(cx, store, options.firewall.then_some(Prompt::Terminal), None, &|_| {})?;
    // Other vendors' failures do not matter for this box; its own stops `start`.
    for (vendor, error) in session.failed_vendors().iter().filter(|(vendor, _)| Some(vendor) != plan.vendor.as_ref()) {
        eprintln!("Note: vendor {vendor} is not usable in this session: {error}");
    }
    let running = start(cx, &session, plan, &|_| {}).await?;
    let agent = cx.agent(Some(&running.agent))?;

    let url = running.open_url(cx)?;
    println!("Box {} is up for {} ({})", running.name, running.repo.display(), agent.title());
    if running.ui.is_some() {
        println!("  Open this link to chat (it works once): {url}");
    } else {
        if running.needs_login(cx)? {
            println!("  Log in first, in another terminal: sandcastle claude-login --path {}", shell_word(&running.repo));
        }
        println!("  Talk to it in the Claude app or at {url} (Remote Control).");
        println!("  Or on a terminal: sandcastle claude --path {}", shell_word(&running.repo));
    }
    if let Some(vendor) = &running.vendor {
        println!("  Vendor: {vendor}");
    }
    println!("  Allowed hosts: {}", running.allowed_hosts.join(", "));
    if !running.repos.is_empty() {
        println!("  Repositories in the box: {}. The agent works on its own clones.", running.repos.join(", "));
        println!("  `sandcastle fetch` (in another terminal) brings its commits into each of them.");
    } else if running.has_repo {
        println!("  The agent works on its own clone. `sandcastle fetch` (in another terminal) brings its commits here.");
    } else {
        println!("  This folder is not a Git repository: the box starts with an empty workspace, and nothing");
        println!("  from the folder is in it. To get the agent's commits later, run `git init` here, then `sandcastle fetch`.");
    }
    println!("Press Ctrl-C to stop the box.");
    if options.open_browser && running.ui.is_some() {
        // `open` is the macOS way to hand a URL to the default browser.
        let _ = std::process::Command::new("open").arg(&url).status();
    }

    let reason = wait_for_stop(cx, &running.name).await;
    if running.llm.is_some() {
        println!("\n{reason} The LLM relay forwarded {} requests.", running.llm_requests());
    } else {
        println!("\n{reason}");
    }
    running.stop(cx, &session)
}

/// A path as one word for a shell command the owner copies.
fn shell_word(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// The hardened box from CLAUDE.md 2.3.
#[allow(clippy::too_many_arguments)]
fn box_spec(
    agent: &dyn Agent,
    config: &Config,
    record: &BoxRecord,
    image: &str,
    config_dir: &Path,
    sources: &[git::Source],
    gateway: IpAddr,
    with_llm: bool,
    password: &str,
) -> BoxSpec {
    let gateway = gateway.to_string();
    // The egress port is the relay's last to listen (see `serve`).
    let label = record.repo.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| record.name.clone());
    let launch = agent.launch(password, (&gateway, EGRESS_PORT), &label);
    let proxy = format!("http://{gateway}:{EGRESS_PORT}");

    let mut spec = BoxSpec::new(&record.name, image);
    spec.command = launch.command;
    spec.env = launch.env;
    // All spellings are needed, and Node's fetch only obeys them with the last one (spike item 6).
    for variable in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
        spec.env.push((variable.into(), proxy.clone()));
    }
    // The LLM relay is reached directly, not through the proxy.
    let no_proxy = if with_llm { gateway } else { "localhost,127.0.0.1".to_string() };
    spec.env.push(("NO_PROXY".into(), no_proxy.clone()));
    spec.env.push(("no_proxy".into(), no_proxy));
    spec.env.push(("NODE_USE_ENV_PROXY".into(), "1".into()));

    spec.network = Network::Named(record.network());
    spec.dns = false;
    spec.readonly_rootfs = true;
    spec.cap_drop = vec!["ALL".into()];
    spec.user = Some(agent.uid().to_string());
    spec.cpus = Some(config.limits.cpus);
    spec.memory = Some(config.limits.memory.clone());
    spec.mounts = vec![
        Mount::Tmpfs { target: "/tmp".into() },
        Mount::Volume { name: record.home_volume(), target: agent.home().into() },
        Mount::Volume { name: record.workspace_volume(), target: agent.workspace().into() },
        Mount::Bind { source: config_dir.to_path_buf(), target: agent.config_dir().into(), readonly: true },
    ];
    for source in sources {
        // Only `.git`, not the working tree: untracked files such as `.env` stay on the host.
        spec.mounts.push(Mount::Bind { source: source.git_dir.clone(), target: source.mount(), readonly: true });
    }
    spec
}

/// The host interface of the box network. It appears shortly after the box starts.
async fn host_interface(gateway: IpAddr, wait: Duration) -> Result<String> {
    let deadline = Instant::now() + wait;
    loop {
        match firewall::interface_for(gateway) {
            Ok(interface) => return Ok(interface),
            Err(error) if Instant::now() > deadline => return Err(error),
            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}

/// The box's address on its network, once the runtime has assigned one.
async fn box_address(cx: &App<'_>, name: &str) -> Result<IpAddr> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = cx.runtime.inspect(name)?;
        if status.state != BoxState::Running {
            bail!("the box stopped right after it started");
        }
        if let Some(address) = status.ipv4 {
            return address.parse().context("the runtime reported an invalid box address");
        }
        if Instant::now() > deadline {
            bail!("the box got no network address within 20 seconds");
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

async fn wait_until_healthy(cx: &App<'_>, name: &str, address: IpAddr, port: u16, path: &'static str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if cx.runtime.inspect(name)?.state != BoxState::Running {
            bail!("the box stopped while the agent was starting");
        }
        let status = tokio::task::spawn_blocking(move || http_status(address, port, path)).await?;
        if status == Some(200) {
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!("the agent did not answer on port {port} within 60 seconds");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// One authenticated request to the agent's API in the box; returns the
/// response body. Small and blocking: it runs a few times per login link.
fn agent_api(address: SocketAddr, authorization: &str, method: &str, path: &str, body: &str) -> Result<String> {
    let timeout = Duration::from_secs(5);
    let mut stream = TcpStream::connect_timeout(&address, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\nAuthorization: {authorization}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    parse_api_response(&response)
}

/// Body of an HTTP/1.1 response with status 200, chunked or not.
fn parse_api_response(response: &[u8]) -> Result<String> {
    let split = response.windows(4).position(|window| window == b"\r\n\r\n");
    let split = split.ok_or_else(|| anyhow!("the agent sent no HTTP response"))?;
    let head = String::from_utf8_lossy(&response[..split]).to_ascii_lowercase();
    let mut rest = &response[split + 4..];
    if head.split(' ').nth(1) != Some("200") {
        bail!("the agent answered {}", head.lines().next().unwrap_or_default());
    }
    if !head.contains("transfer-encoding: chunked") {
        return Ok(String::from_utf8_lossy(rest).into_owned());
    }
    // Chunked: a hex length line, that many bytes, CRLF, until a zero length.
    let mut body = Vec::new();
    while let Some(line_end) = rest.windows(2).position(|window| window == b"\r\n") {
        let size = usize::from_str_radix(String::from_utf8_lossy(&rest[..line_end]).trim(), 16)
            .context("bad chunk size from the agent")?;
        let start = line_end + 2;
        if size == 0 || rest.len() < start + size {
            break;
        }
        body.extend_from_slice(&rest[start..start + size]);
        rest = rest.get(start + size + 2..).unwrap_or_default();
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Status code of a plain HTTP GET, or `None` if the request failed.
fn http_status(address: IpAddr, port: u16, path: &str) -> Option<u16> {
    let timeout = Duration::from_secs(2);
    let mut stream = TcpStream::connect_timeout(&SocketAddr::new(address, port), timeout).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    write!(stream, "GET {path} HTTP/1.0\r\nHost: {address}:{port}\r\n\r\n").ok()?;
    let mut head = [0u8; 16];
    stream.read_exact(&mut head).ok()?;
    // "HTTP/1.1 200 ..."
    std::str::from_utf8(&head).ok()?.split(' ').nth(1)?.parse().ok()
}

/// Returns when the user presses Ctrl-C or the box stops by itself.
async fn wait_for_stop(cx: &App<'_>, name: &str) -> &'static str {
    let mut check = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return "Stopping.",
            _ = check.tick() => {
                // An inspect error is not proof that the box is gone; keep waiting.
                if matches!(cx.runtime.inspect(name), Ok(status) if status.state != BoxState::Running) {
                    return "The box stopped by itself.";
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_box_gets_the_asked_kept_or_only_vendor() {
        let two = ["requesty".to_string(), "work".to_string()];
        assert_eq!(choose_vendor(&two, Some("work"), Some("requesty")).unwrap(), "work");
        assert_eq!(choose_vendor(&two, None, Some("requesty")).unwrap(), "requesty");
        assert!(choose_vendor(&two, None, None).unwrap_err().to_string().contains("choose one"));
        assert!(choose_vendor(&two, Some("other"), None).is_err());
        assert!(choose_vendor(&two, None, Some("gone")).unwrap_err().to_string().contains("no longer configured"));
        let one = ["default".to_string()];
        assert_eq!(choose_vendor(&one, None, None).unwrap(), "default");
        // A box from before vendors, or whose vendor was renamed, with one vendor left.
        assert_eq!(choose_vendor(&one, None, Some("gone")).unwrap(), "default");
        assert!(choose_vendor(&[], None, None).is_err());
    }

    #[test]
    fn a_box_keeps_its_agent() {
        assert_eq!(choose_agent(None, None, "opencode").unwrap(), "opencode");
        assert_eq!(choose_agent(Some("claude-code"), None, "opencode").unwrap(), "claude-code");
        assert_eq!(choose_agent(None, Some("claude-code"), "opencode").unwrap(), "claude-code");
        assert_eq!(choose_agent(Some("claude-code"), Some("claude-code"), "opencode").unwrap(), "claude-code");
        assert!(choose_agent(Some("opencode"), Some("claude-code"), "opencode").unwrap_err().to_string().contains("delete the box"));
    }

    #[test]
    fn a_box_reaches_the_global_hosts_and_its_own() {
        let global = ["github.com".to_string(), "registry.npmjs.org".to_string()];
        let extra = ["pypi.org".to_string(), "github.com".to_string()];
        assert_eq!(allowed_hosts(&global, &extra), ["github.com", "registry.npmjs.org", "pypi.org"]);
    }

    use super::*;

    #[test]
    fn api_responses_are_read_plain_and_chunked() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        assert_eq!(parse_api_response(plain).unwrap(), "{}");
        // The second chunk starts in the middle of a two-byte character.
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"\xc3\r\n3\r\n\xa4\"}\r\n0\r\n\r\n";
        assert_eq!(parse_api_response(chunked).unwrap(), "{\"\u{e4}\"}");
        assert!(parse_api_response(b"HTTP/1.1 401 Unauthorized\r\n\r\n").is_err());
        assert!(parse_api_response(b"garbage").is_err());
    }
}
